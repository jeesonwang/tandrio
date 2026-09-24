use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent::AgentDefinition;
use chat::ChatStateHandle;
use protocol::{
    ApiBackend, ConversationItem, ConversationResponse, ImageRef, ImageSpan, ProviderScope,
    UserItem,
};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, FollowUpRoute, QueuedPromptView, SessionCommand, SessionEvent, SessionEventReceiver,
    SessionHandle, SessionWiring, TurnKey, TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::AtomicPermission;

const PLACEHOLDER: &str = "[Image: a.png]";
const PROMPT_TEXT: &str = "[Image: a.png] look";

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn path_span(id: &str, placeholder: &str) -> ImageSpan {
    ImageSpan {
        id: id.into(),
        start: 0,
        end: PLACEHOLDER.len(),
        placeholder: placeholder.into(),
        image: ImageRef::path("/tmp/a.png"),
    }
}

fn attached_span() -> ImageSpan {
    path_span("img-a", PLACEHOLDER)
}

fn mismatched_span() -> ImageSpan {
    path_span("img-bad", "[Image: other]")
}

fn write_skill(dir: &Path) {
    let skill_dir = dir.join(".nanobuild").join("skills").join("review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review the notes.\n---\nReview the notes.\n",
    )
    .unwrap();
}

async fn spawn_session(
    cwd: PathBuf,
    scripts: Vec<ScriptedResponse>,
) -> (SessionHandle, ChatStateHandle) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    (handle, chat)
}

fn send_prompt(
    handle: &SessionHandle,
    prompt_id: &str,
    text: &str,
    image_spans: Vec<ImageSpan>,
    route: FollowUpRoute,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        image_spans,
        route,
        respond_to: tx,
    });
    rx
}

fn send_skill(
    handle: &SessionHandle,
    prompt_id: &str,
    original_input: &str,
    image_spans: Vec<ImageSpan>,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::SkillPrompt {
        prompt_id: prompt_id.into(),
        name: "review".into(),
        args: "look".into(),
        original_input: original_input.into(),
        image_spans,
        respond_to: tx,
    });
    rx
}

async fn wait_queue<F>(
    ev: &mut SessionEventReceiver,
    pred: F,
) -> (Option<String>, Vec<QueuedPromptView>)
where
    F: Fn(&Option<String>, &[QueuedPromptView]) -> bool,
{
    loop {
        let event = timeout(Duration::from_secs(2), ev.recv())
            .await
            .expect("queue state timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued,
            ..
        } = event
        {
            if pred(&running_prompt_id, &queued) {
                return (running_prompt_id, queued);
            }
        }
    }
}

async fn wait_running_key(ev: &mut SessionEventReceiver, prompt_id: &str) -> TurnKey {
    loop {
        let event = timeout(Duration::from_secs(2), ev.recv())
            .await
            .expect("running key timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState {
            running_key: Some(key),
            ..
        } = event
        {
            if key.prompt_id == prompt_id {
                return key;
            }
        }
    }
}

async fn outcome_within(rx: oneshot::Receiver<TurnOutcome>, label: &str) -> TurnOutcome {
    timeout(Duration::from_secs(5), rx)
        .await
        .unwrap_or_else(|_| panic!("{label} oneshot timed out"))
        .unwrap_or_else(|_| panic!("{label} oneshot dropped"))
}

fn user_containing<'a>(items: &'a [ConversationItem], needle: &str) -> &'a UserItem {
    for item in items {
        if let ConversationItem::User(user) = item {
            if user.content.contains(needle) {
                return user;
            }
        }
    }
    panic!("missing user containing {needle}");
}

fn skill_user(items: &[ConversationItem]) -> &UserItem {
    for item in items.iter().rev() {
        if let ConversationItem::User(user) = item {
            if user.skill_invocation.is_some() {
                return user;
            }
        }
    }
    panic!("missing skill user: {items:?}");
}

fn interjection_containing<'a>(items: &'a [ConversationItem], needle: &str) -> &'a UserItem {
    for item in items {
        if let ConversationItem::User(user) = item {
            if user.interjection && user.content.contains(needle) {
                return user;
            }
        }
    }
    panic!("missing interjection containing {needle}: {items:?}");
}

#[tokio::test]
async fn prompt_span_becomes_user_image() {
    let dir = tempfile::tempdir().unwrap();
    write_skill(dir.path());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let steer_started = Arc::new(Notify::new());
    let steer_release = Arc::new(Notify::new());
    let (handle, chat) = spawn_session(
        dir.path().to_path_buf(),
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("blocker", vec![]),
                }],
            },
            completed_text("from-prompt"),
            completed_text("from-skill"),
            ScriptedResponse::Gated {
                started: steer_started.clone(),
                release: steer_release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("draft", vec![]),
                }],
            },
            completed_text("after-steer"),
        ],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
    let span = attached_span();

    let blocker = send_prompt(
        &handle,
        "block",
        "running",
        Vec::new(),
        FollowUpRoute::Queue,
    );
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("blocker should start");

    let queued = send_prompt(
        &handle,
        "img",
        PROMPT_TEXT,
        vec![span.clone()],
        FollowUpRoute::Queue,
    );
    let (_, before) = wait_queue(&mut events, |running, queued| {
        running.as_deref() == Some("block") && queued.len() == 1 && queued[0].prompt_id == "img"
    })
    .await;
    assert_eq!(before[0].text, PROMPT_TEXT);
    assert_eq!(before[0].image_spans, vec![span.clone()]);

    let bad = send_prompt(
        &handle,
        "bad",
        PROMPT_TEXT,
        vec![mismatched_span()],
        FollowUpRoute::Queue,
    );
    assert_eq!(
        outcome_within(bad, "invalid prompt").await,
        TurnOutcome::Error {
            message: "image attachment state invalid".into(),
        }
    );
    let bad_skill = send_skill(&handle, "bad-skill", PROMPT_TEXT, vec![mismatched_span()]);
    assert_eq!(
        outcome_within(bad_skill, "invalid skill").await,
        TurnOutcome::Error {
            message: "image attachment state invalid".into(),
        }
    );
    handle.send(SessionCommand::QueueAbortEdit { drain: false });
    let (_, after) = wait_queue(&mut events, |running, queued| {
        running.as_deref() == Some("block") && queued.len() == 1 && queued[0].prompt_id == "img"
    })
    .await;
    assert_eq!(after, before);

    release.notify_one();
    assert!(matches!(
        outcome_within(blocker, "blocker").await,
        TurnOutcome::Completed { .. }
    ));
    assert!(matches!(
        outcome_within(queued, "image prompt").await,
        TurnOutcome::Completed { .. }
    ));
    let prompt_items = chat.items().await.unwrap();
    let prompt_user = user_containing(&prompt_items, PROMPT_TEXT);
    assert_eq!(prompt_user.content, PROMPT_TEXT);
    assert_eq!(prompt_user.images, vec![ImageRef::path("/tmp/a.png")]);

    let skill = send_skill(&handle, "skill", PROMPT_TEXT, vec![span.clone()]);
    let skill_outcome = outcome_within(skill, "skill").await;
    assert!(
        matches!(skill_outcome, TurnOutcome::Completed { .. }),
        "{skill_outcome:?}"
    );
    let items = chat.items().await.unwrap();
    let skill_user = skill_user(&items);
    assert_eq!(
        skill_user.skill_invocation.as_ref().unwrap().original_input,
        PROMPT_TEXT
    );
    assert!(
        !skill_user.content.contains("[Image:"),
        "{}",
        skill_user.content
    );
    assert_eq!(skill_user.images, vec![ImageRef::path("/tmp/a.png")]);

    let host = send_prompt(
        &handle,
        "host",
        "host-turn",
        Vec::new(),
        FollowUpRoute::Queue,
    );
    timeout(Duration::from_secs(2), steer_started.notified())
        .await
        .expect("steer host should start");
    let key = wait_running_key(&mut events, "host").await;
    let steer = send_prompt(
        &handle,
        "steer",
        PROMPT_TEXT,
        vec![span],
        FollowUpRoute::SteerCurrent {
            expected_target: key,
        },
    );
    wait_queue(&mut events, |_, queued| {
        queued
            .iter()
            .any(|row| row.prompt_id == "steer" && row.inject)
    })
    .await;
    steer_release.notify_one();
    let host_outcome = outcome_within(host, "steer host").await;
    assert!(
        matches!(host_outcome, TurnOutcome::Completed { .. }),
        "{host_outcome:?}"
    );
    let steer_outcome = outcome_within(steer, "steer").await;
    assert!(
        matches!(steer_outcome, TurnOutcome::Steered { .. }),
        "{steer_outcome:?}"
    );
    let steered_items = chat.items().await.unwrap();
    let steered = interjection_containing(&steered_items, PROMPT_TEXT);
    assert_eq!(steered.images, vec![ImageRef::path("/tmp/a.png")]);
    handle.send(SessionCommand::Shutdown);
}

fn user_count(items: &[ConversationItem]) -> usize {
    let mut count = 0;
    for item in items {
        if matches!(item, ConversationItem::User(_)) {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn idle_reject_mismatched_prompt_span() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, chat) = spawn_session(
        dir.path().to_path_buf(),
        vec![completed_text("should-not-run")],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
    let before = user_count(&chat.items().await.unwrap());
    let rejected = send_prompt(
        &handle,
        "idle-bad",
        PROMPT_TEXT,
        vec![mismatched_span()],
        FollowUpRoute::Queue,
    );
    assert_eq!(
        outcome_within(rejected, "idle invalid prompt").await,
        TurnOutcome::Error {
            message: "image attachment state invalid".into(),
        }
    );
    let after_items = chat.items().await.unwrap();
    assert_eq!(
        user_count(&after_items),
        before,
        "rejected idle submit must not persist a user item: {after_items:?}"
    );
    loop {
        match timeout(Duration::from_millis(50), events.recv()).await {
            Ok(Some(SessionEvent::PromptStarted { prompt_id, .. })) => {
                panic!("rejected idle submit started {prompt_id}");
            }
            Ok(Some(SessionEvent::PromptQueueState {
                running_prompt_id,
                queued,
                ..
            })) => {
                assert!(
                    running_prompt_id.is_none() && queued.is_empty(),
                    "rejected idle submit must not publish a queue change: running={running_prompt_id:?} queued={queued:?}"
                );
                panic!("rejected idle submit published a queue state");
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    handle.send(SessionCommand::Shutdown);
}
