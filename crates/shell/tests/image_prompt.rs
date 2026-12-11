use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chat::{ChatStateHandle, ClientContentStore};
use protocol::{
    ApiBackend, ClientMessageMeta, ConversationItem, ConversationResponse, ImageRef, ImageSpan,
    ProviderScope, UserItem,
};
use sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    AgentHost, ClientSubmission, FollowUpRoute, QueuedPromptView, RewindReport, SessionCommand,
    SessionEvent, SessionEventReceiver, SessionHandle, SessionWiring, TurnKey, TurnOutcome,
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
        "gpt-5",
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
    let skill_dir = dir.join(".tandrio").join("skills").join("review");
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
    let (handle, chat, _) = spawn_captured_session(cwd, scripts).await;
    (handle, chat)
}

async fn spawn_captured_session(
    cwd: PathBuf,
    scripts: Vec<ScriptedResponse>,
) -> (SessionHandle, ChatStateHandle, ScriptedProbe) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    (handle, chat, probe)
}

#[tokio::test]
async fn quoted_mention_attaches_only_the_selected_range() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("docs/design"), "WRONG_PREFIX_FILE").unwrap();
    let body = (1..=8)
        .map(|line| format!("picked-{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.path().join("docs/design notes.md"), body).unwrap();
    std::fs::write(dir.path().join("recovered.md"), "RECOVERED_ATTACHMENT").unwrap();
    let (handle, chat, probe) =
        spawn_captured_session(dir.path().to_path_buf(), vec![completed_text("done")]).await;
    let input = r#"Read @"docs/design notes.md":3-8, exactly.
Read @"docs/design notes.md":3-8 and @docs/design notes.md alongside @"missing file" or @missing.
Leave @, @ user@example.com, \@docs/design and @"unterminated @recovered.md in the text."#;
    let outcome = send_prompt(&handle, "quoted", input, vec![], FollowUpRoute::Queue);
    assert!(matches!(
        outcome_within(outcome, "quoted mention").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let provider_text = &user_containing(&requests[0].items, input).content;
    assert!(!provider_text.contains("WRONG_PREFIX_FILE"));
    assert!(provider_text.contains("<attached_file path=\"recovered.md\">\nRECOVERED_ATTACHMENT\n"));
    assert!(provider_text.contains("picked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8"));
    assert!(!provider_text.contains("picked-2"));
    assert_eq!(
        user_containing(&chat.items().await.unwrap(), input).content,
        input
    );
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn image_boundary_survives_replaying_persisted_prompt_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(
        dir.path().join("docs/design notes.md"),
        "UNINTENDED_ATTACHMENT",
    )
    .unwrap();
    std::fs::write(dir.path().join("independent.md"), "INDEPENDENT_ATTACHMENT").unwrap();
    let (handle, chat, probe) = spawn_captured_session(
        dir.path().to_path_buf(),
        vec![completed_text("original"), completed_text("replayed")],
    )
    .await;
    let input = r#"@[Image #1]"docs/design notes.md"
Read @"independent.md":L1"#;
    let label = "[Image #1]";
    let span = ImageSpan {
        id: "prompt-image".into(),
        start: 1,
        end: 1 + label.len(),
        placeholder: label.into(),
        image: ImageRef::path("/tmp/a.png"),
    };
    let outcome = send_prompt(
        &handle,
        "original",
        input,
        vec![span.clone()],
        FollowUpRoute::Queue,
    );
    assert!(matches!(
        outcome_within(outcome, "original with image").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let original = user_containing(&requests[0].items, input);
    assert_eq!(original.images, vec![span.image]);
    assert!(!original.content.contains("UNINTENDED_ATTACHMENT"));
    assert!(original.content.contains("INDEPENDENT_ATTACHMENT"));

    let items = chat.items().await.unwrap();
    let replay = user_containing(&items, input)
        .user_authored_text
        .as_deref()
        .unwrap();
    let outcome = send_prompt(&handle, "replayed", replay, vec![], FollowUpRoute::Queue);
    assert!(matches!(
        outcome_within(outcome, "replayed without image").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let replayed = user_containing(&requests[1].items, replay);
    assert!(replayed.images.is_empty());
    assert!(!replayed.content.contains("UNINTENDED_ATTACHMENT"));
    assert!(replayed.content.contains("INDEPENDENT_ATTACHMENT"));
    assert_eq!(
        replay,
        "@\n\"docs/design notes.md\"\nRead @\"independent.md\":L1"
    );
    handle.send(SessionCommand::Shutdown);
}

#[cfg(unix)]
#[tokio::test]
async fn unix_mention_labels_keep_distinct_provider_attachments() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("a")).unwrap();
    std::fs::write(dir.path().join(r"a\b.rs"), "backslash file").unwrap();
    std::fs::write(dir.path().join("a/b.rs"), "nested file").unwrap();
    let (handle, chat, probe) =
        spawn_captured_session(dir.path().to_path_buf(), vec![completed_text("done")]).await;
    let input = r#"@"a\\b.rs" @"a/b.rs""#;
    let outcome = send_prompt(&handle, "distinct", input, vec![], FollowUpRoute::Queue);
    assert!(matches!(
        outcome_within(outcome, "distinct paths").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let provider = user_containing(&requests[0].items, input);
    assert_eq!(provider.content, format!("{input}\n\n<attached_file path=\"a\\b.rs\">\nbackslash file\n</attached_file>\n\n<attached_file path=\"a/b.rs\">\nnested file\n</attached_file>"));
    assert_eq!(
        user_containing(&chat.items().await.unwrap(), input).content,
        input
    );
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn deleted_queued_mention_is_sent_as_prose() {
    edited_queued_mention(false).await;
}

#[tokio::test]
async fn edited_queued_mention_steers_with_its_exact_range() {
    edited_queued_mention(true).await;
}

async fn edited_queued_mention(steer: bool) {
    let dir = tempfile::tempdir().unwrap();
    let docs = dir.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("deleted.md"), "DELETED_ATTACHMENT").unwrap();
    std::fs::write(docs.join("design"), "WRONG_PREFIX_FILE").unwrap();
    std::fs::write(
        docs.join("design notes.md"),
        "skip-1\nskip-2\npicked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8\nskip-9",
    )
    .unwrap();
    std::fs::write(docs.join("present.md"), "STILL_PRESENT_ATTACHMENT").unwrap();
    let (started, release, blocker_script) = gated_blocker();
    let (handle, _, probe) = spawn_captured_session(
        dir.path().to_path_buf(),
        vec![blocker_script, completed_text("done")],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
    let blocker = send_prompt(&handle, "block", "running", vec![], FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let key = wait_running_key(&mut events, "block").await;
    let queued = send_prompt(
        &handle,
        "mention",
        "queued draft",
        vec![],
        FollowUpRoute::Queue,
    );
    wait_queue(&mut events, |_, rows| {
        rows.iter().any(|row| row.prompt_id == "mention")
    })
    .await;
    let text = format!(
        r#"{PLACEHOLDER}@"docs/design notes.md":L3-L8 @"docs/deleted.md" @"docs/present.md""#
    );
    let spans = vec![attached_span()];
    handle.send(SessionCommand::QueueBeginEdit {
        prompt_id: "mention".into(),
    });
    handle.send(SessionCommand::QueueEdit {
        prompt_id: "mention".into(),
        text: text.clone(),
        image_spans: spans.clone(),
        drain: false,
    });
    wait_queue(&mut events, |_, rows| {
        rows.iter()
            .any(|row| row.text == text && row.image_spans == spans)
    })
    .await;
    std::fs::remove_file(docs.join("deleted.md")).unwrap();
    if steer {
        handle.send(SessionCommand::QueueSteer {
            prompt_id: "mention".into(),
            expected_target: key,
        });
        wait_queue(&mut events, |_, rows| {
            rows.iter()
                .any(|row| row.prompt_id == "mention" && row.inject)
        })
        .await;
    }
    release.notify_one();
    let outcome = outcome_within(queued, "edited mention").await;
    if steer {
        assert!(
            matches!(outcome, TurnOutcome::Steered { .. }),
            "{outcome:?}"
        );
    } else {
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
    }
    assert!(matches!(
        outcome_within(blocker, "blocker").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let items = &requests.last().unwrap().items;
    let token = r#"@"docs/design notes.md":L3-L8"#;
    let user = if steer {
        interjection_containing(items, token)
    } else {
        user_containing(items, token)
    };
    let provider_text = &user.content;
    assert!(provider_text.contains(r#"@"docs/deleted.md""#));
    assert!(provider_text.contains("STILL_PRESENT_ATTACHMENT"));
    assert!(provider_text.contains("<attached_file path=\"docs/design notes.md\" lines=\"3-8\">\npicked-3\npicked-4\npicked-5\npicked-6\npicked-7\npicked-8\n</attached_file>"));
    assert!(!provider_text.contains("DELETED_ATTACHMENT"));
    assert!(!provider_text.contains("WRONG_PREFIX_FILE"));
    assert!(!provider_text.contains("skip-2") && !provider_text.contains("skip-9"));
    assert_eq!(user.images, vec![spans[0].image.clone()]);
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn acp_structured_prompt_does_not_attach_file_mentions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("private.txt"), "UNEXPECTED_ATTACHMENT").unwrap();
    let (handle, chat, probe) =
        spawn_captured_session(dir.path().to_path_buf(), vec![completed_text("done")]).await;
    let input = r#"Keep @"private.txt" as structured client text."#;
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let staged = store
        .stage(vec![serde_json::json!({"type": "text", "text": input})])
        .await
        .unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let meta = ClientMessageMeta {
        message_id: "structured-message".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    let (accept, accepted) = oneshot::channel();
    let (respond_to, done) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "structured".into(),
        text: input.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        accepted_to: Some(accept),
        client_submission: Some(ClientSubmission::new(prepared, meta).with_legacy_file_mentions()),
        respond_to,
    });
    let receipt = timeout(Duration::from_secs(3), accepted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(receipt.message_id, "structured-message");
    assert!(matches!(
        outcome_within(done, "structured prompt").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    assert_eq!(user_containing(&requests[0].items, input).content, input);
    assert_eq!(
        user_containing(&chat.items().await.unwrap(), input).content,
        input
    );
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn acp_queued_mentions_use_only_normalized_authored_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "unselected\nEDITOR_NOTE").unwrap();
    std::fs::write(dir.path().join("resource.txt"), "UNEXPECTED_RESOURCE_READ").unwrap();
    let (started, release, blocker_script) = gated_blocker();
    let (handle, chat, probe) = spawn_captured_session(
        dir.path().to_path_buf(),
        vec![blocker_script, completed_text("done")],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
    let blocker = send_prompt(&handle, "blocker", "running", vec![], FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let authored = "Please read @notes.txt:2\n";
    let text = format!("{authored}@resource.txt\n");
    let store = ClientContentStore::open(&dir.path().join("session.jsonl")).unwrap();
    let blocks = vec![
        serde_json::json!({"type": "text", "text": authored.trim_end()}),
        serde_json::json!({"type": "resource_link", "name": "@resource.txt", "uri": "file:///resource.txt"}),
    ];
    let staged = store.stage(blocks).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let meta = ClientMessageMeta {
        message_id: "queued-client-message".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    let (accept, accepted) = oneshot::channel();
    let (respond_to, done) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "queued-client".into(),
        text: text.clone(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        accepted_to: Some(accept),
        client_submission: Some(
            ClientSubmission::new(prepared, meta)
                .with_user_authored_text(authored)
                .with_legacy_file_mentions(),
        ),
        respond_to,
    });
    wait_queue(&mut events, |_, queued| {
        queued.iter().any(|row| row.prompt_id == "queued-client")
    })
    .await;
    release.notify_one();
    assert!(matches!(
        outcome_within(blocker, "blocker").await,
        TurnOutcome::Completed { .. }
    ));
    let receipt = timeout(Duration::from_secs(3), accepted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(receipt.message_id, "queued-client-message");
    assert!(matches!(
        outcome_within(done, "queued client").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let user = user_containing(&requests.last().unwrap().items, &text);
    assert!(user.content.contains(
        "<attached_file path=\"notes.txt\" lines=\"2-2\">\nEDITOR_NOTE\n</attached_file>"
    ));
    assert!(
        !user.content.contains("unselected") && !user.content.contains("UNEXPECTED_RESOURCE_READ")
    );
    let persisted = chat.items().await.unwrap();
    let stored = user_containing(&persisted, &text);
    assert_eq!(stored.content, text);
    assert_eq!(stored.user_authored_text.as_deref(), Some(authored));
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn acp_plain_text_steer_keeps_legacy_file_mention_syntax() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "unselected\nSTEER_NOTE").unwrap();
    std::fs::write(dir.path().join("private.txt"), "UNEXPECTED_QUOTED_READ").unwrap();
    std::fs::write(dir.path().join("notes.txt:L2"), "literal colon filename").unwrap();
    let (started, release, blocker_script) = gated_blocker();
    let (handle, _, probe) = spawn_captured_session(
        dir.path().to_path_buf(),
        vec![blocker_script, completed_text("done")],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
    let blocker = send_prompt(&handle, "blocker", "running", vec![], FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let key = wait_running_key(&mut events, "blocker").await;
    let input = r#"Use @notes.txt:2 and @notes.txt:L2 and keep @"private.txt" literal"#;
    let steer = send_prompt(
        &handle,
        "client-steer",
        input,
        vec![],
        FollowUpRoute::ClientSteer {
            expected_target: key,
        },
    );
    wait_queue(&mut events, |_, queued| {
        queued
            .iter()
            .any(|row| row.prompt_id == "client-steer" && row.inject)
    })
    .await;
    release.notify_one();
    assert!(matches!(
        outcome_within(steer, "client steer").await,
        TurnOutcome::Steered { .. }
    ));
    assert!(matches!(
        outcome_within(blocker, "blocker").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let user = interjection_containing(&requests.last().unwrap().items, input);
    assert!(user.content.contains(
        "<attached_file path=\"notes.txt\" lines=\"2-2\">\nSTEER_NOTE\n</attached_file>"
    ));
    assert!(user.content.contains(
        "<attached_file path=\"notes.txt:L2\">\nliteral colon filename\n</attached_file>"
    ));
    assert!(
        !user.content.contains("unselected") && !user.content.contains("UNEXPECTED_QUOTED_READ")
    );
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn skill_mentions_only_use_supplied_arguments() {
    let dir = tempfile::tempdir().unwrap();
    write_mention_skill(dir.path());
    let (handle, _, probe) =
        spawn_captured_session(dir.path().to_path_buf(), vec![completed_text("done")]).await;
    let args = "@argument.txt";
    let input = format!("/skills review {args}");
    let outcome = send_skill_args(&handle, "skill", &input, args, vec![]);
    assert!(matches!(
        outcome_within(outcome, "skill mention").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    let user = skill_user(&requests[0].items);
    let provider_text = &user.content;
    assert!(
        provider_text.contains("ARG_ATTACHMENT") && !provider_text.contains("TEMPLATE_ATTACHMENT")
    );
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn mention_skill_arguments_survive_persisted_queue_and_steer() {
    for route in ["immediate", "queued", "edited", "steered"] {
        let dir = tempfile::tempdir().unwrap();
        write_mention_skill(dir.path());
        std::fs::write(dir.path().join("joined.txt"), "JOINED_ATTACHMENT").unwrap();
        std::fs::write(
            dir.path().join("joined path.txt"),
            "QUOTED_JOINED_ATTACHMENT",
        )
        .unwrap();
        let filler = "x".repeat(skills::MAX_SKILL_ARGS_BYTES - 128);
        let args = format!(
            "{filler} @{PLACEHOLDER}joined.txt @\"joined{PLACEHOLDER} path.txt\" @argument.txt"
        );
        let input = format!("/skills review {args}");
        let authored_text =
            format!("/skills review {filler} @\njoined.txt @\"joined\n path.txt\" @argument.txt");
        let spans: Vec<_> = input
            .match_indices(PLACEHOLDER)
            .enumerate()
            .map(|(index, (start, _))| {
                let mut span = path_span(&format!("image-{index}"), PLACEHOLDER);
                span.start = start;
                span.end += start;
                span
            })
            .collect();
        let actual_args = args.replace(PLACEHOLDER, "");
        let (started, release, blocker_script) = gated_blocker();
        let mut scripts = vec![completed_text("skill result")];
        if route != "immediate" {
            scripts.insert(0, blocker_script);
        }
        let (handle, chat, probe) = spawn_captured_session(dir.path().to_path_buf(), scripts).await;
        let mut events = handle.subscribe().unwrap();
        let blocker = if route != "immediate" {
            let blocker = send_prompt(&handle, "block", "running", vec![], FollowUpRoute::Queue);
            timeout(Duration::from_secs(2), started.notified())
                .await
                .unwrap();
            Some(blocker)
        } else {
            None
        };
        let skill = if route == "edited" {
            send_skill(&handle, "skill", "/skills review look", vec![])
        } else {
            send_skill_args(&handle, "skill", &input, &actual_args, spans.clone())
        };
        if route != "immediate" {
            let key = wait_running_key(&mut events, "block").await;
            wait_queue(&mut events, |_, queued| {
                queued.iter().any(|row| row.prompt_id == "skill")
            })
            .await;
            if route == "edited" {
                handle.send(SessionCommand::QueueBeginEdit {
                    prompt_id: "skill".into(),
                });
                handle.send(SessionCommand::QueueEdit {
                    prompt_id: "skill".into(),
                    text: input.clone(),
                    image_spans: spans,
                    drain: false,
                });
                wait_queue(&mut events, |_, queued| {
                    queued.iter().any(|row| row.text == input)
                })
                .await;
            }
            if route == "steered" {
                handle.send(SessionCommand::QueueSteer {
                    prompt_id: "skill".into(),
                    expected_target: key,
                });
                wait_queue(&mut events, |_, queued| {
                    queued
                        .iter()
                        .any(|row| row.prompt_id == "skill" && row.inject)
                })
                .await;
            }
            release.notify_one();
        }
        let outcome = outcome_within(skill, route).await;
        if route == "steered" {
            assert!(
                matches!(outcome, TurnOutcome::Steered { .. }),
                "{outcome:?}"
            );
        } else {
            assert!(
                matches!(outcome, TurnOutcome::Completed { .. }),
                "{route}: {outcome:?}"
            );
        }
        if let Some(blocker) = blocker {
            assert!(matches!(
                outcome_within(blocker, "blocker").await,
                TurnOutcome::Completed { .. }
            ));
        }
        let requests = probe.captured_requests();
        let requested = &requests.last().unwrap().items;
        let persisted = chat.items().await.unwrap();
        let (provider, stored) = if route == "steered" {
            (
                interjection_containing(requested, &input),
                interjection_containing(&persisted, &input),
            )
        } else {
            (skill_user(requested), skill_user(&persisted))
        };
        assert!(provider.content.contains("ARG_ATTACHMENT"), "{route}");
        assert!(!provider.content.contains("TEMPLATE_ATTACHMENT"), "{route}");
        assert!(!provider.content.contains("JOINED_ATTACHMENT"), "{route}");
        assert_eq!(
            stored.images,
            vec![ImageRef::path("/tmp/a.png"); 2],
            "{route}"
        );
        assert_eq!(
            stored.user_authored_text.as_deref(),
            Some(authored_text.as_str()),
            "{route}"
        );
        handle.send(SessionCommand::Shutdown);
    }
}

fn write_mention_skill(dir: &Path) {
    write_skill(dir);
    std::fs::write(dir.join(".tandrio/skills/review/SKILL.md"), "---\nname: review\ndescription: Review the notes.\n---\nReview the template @template.txt here.\n").unwrap();
    std::fs::write(dir.join("template.txt"), "TEMPLATE_ATTACHMENT").unwrap();
    std::fs::write(dir.join("argument.txt"), "ARG_ATTACHMENT").unwrap();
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
        accepted_to: None,
        client_submission: None,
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
    send_skill_args(handle, prompt_id, original_input, "look", image_spans)
}

fn send_skill_args(
    handle: &SessionHandle,
    prompt_id: &str,
    original_input: &str,
    args: &str,
    image_spans: Vec<ImageSpan>,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::SkillPrompt {
        prompt_id: prompt_id.into(),
        name: "review".into(),
        args: args.into(),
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
    assert_eq!(prompt_user.user_authored_text.as_deref(), Some(" look"));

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
    assert_eq!(skill_user.user_authored_text.as_deref(), Some(" look"));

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
    assert_eq!(steered.user_authored_text.as_deref(), Some(" look"));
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

fn gated_blocker() -> (Arc<Notify>, Arc<Notify>, ScriptedResponse) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let script = ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("blocker", vec![]),
        }],
    };
    (started, release, script)
}

async fn rewind_target(handle: &SessionHandle, target: Option<u64>) -> RewindReport {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("rewind timed out")
        .expect("rewind dropped")
}

#[tokio::test]
async fn queue_edit_image_span_save_persists_empty() {
    let dir = tempfile::tempdir().unwrap();
    let (started, release, blocker_script) = gated_blocker();
    let (handle, chat) = spawn_session(
        dir.path().to_path_buf(),
        vec![blocker_script, completed_text("from-edited")],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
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
        vec![attached_span()],
        FollowUpRoute::Queue,
    );
    wait_queue(&mut events, |running, queued| {
        running.as_deref() == Some("block") && queued.len() == 1 && queued[0].prompt_id == "img"
    })
    .await;
    handle.send(SessionCommand::QueueEdit {
        prompt_id: "img".into(),
        text: "look".into(),
        image_spans: Vec::new(),
        drain: false,
    });
    let (_, rows) = wait_queue(&mut events, |running, queued| {
        running.as_deref() == Some("block")
            && queued.len() == 1
            && queued[0].text == "look"
            && queued[0].image_spans.is_empty()
    })
    .await;
    assert_eq!(rows[0].text, "look");
    assert!(rows[0].image_spans.is_empty());
    release.notify_one();
    assert!(matches!(
        outcome_within(blocker, "blocker").await,
        TurnOutcome::Completed { .. }
    ));
    assert!(matches!(
        outcome_within(queued, "edited image prompt").await,
        TurnOutcome::Completed { .. }
    ));
    let edited_items = chat.items().await.unwrap();
    let edited = user_containing(&edited_items, "look");
    assert_eq!(edited.content, "look");
    assert!(edited.images.is_empty());
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_edit_image_span_invalid_keeps_previous_row() {
    let dir = tempfile::tempdir().unwrap();
    let (started, release, blocker_script) = gated_blocker();
    let (handle, chat) = spawn_session(
        dir.path().to_path_buf(),
        vec![
            blocker_script,
            completed_text("from-image"),
            completed_text("from-next"),
        ],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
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
    let image = send_prompt(
        &handle,
        "img",
        PROMPT_TEXT,
        vec![attached_span()],
        FollowUpRoute::Queue,
    );
    let next = send_prompt(&handle, "next", "next", Vec::new(), FollowUpRoute::Queue);
    let (_, before) = wait_queue(&mut events, |running, queued| {
        running.as_deref() == Some("block") && queued.len() == 2 && queued[0].prompt_id == "img"
    })
    .await;
    handle.send(SessionCommand::QueueEdit {
        prompt_id: "img".into(),
        text: "changed".into(),
        image_spans: vec![mismatched_span()],
        drain: true,
    });
    let notice = timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::Notice { text }) => return text,
                Some(SessionEvent::PromptStarted { prompt_id, .. }) => {
                    panic!("invalid edit started {prompt_id}");
                }
                Some(SessionEvent::PromptQueueState { queued, .. }) => {
                    assert_eq!(queued, before, "invalid edit must keep the queued rows");
                }
                Some(_) => {}
                None => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("invalid edit should surface an error");
    assert_eq!(notice, "image attachment state invalid");
    release.notify_one();
    assert!(matches!(
        outcome_within(blocker, "blocker").await,
        TurnOutcome::Completed { .. }
    ));
    assert!(matches!(
        outcome_within(image, "kept image head").await,
        TurnOutcome::Completed { .. }
    ));
    assert!(matches!(
        outcome_within(next, "following row").await,
        TurnOutcome::Completed { .. }
    ));
    let kept_items = chat.items().await.unwrap();
    let kept = user_containing(&kept_items, PROMPT_TEXT);
    assert_eq!(kept.images, vec![ImageRef::path("/tmp/a.png")]);
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn queue_edit_skill_args_omit_image_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    write_skill(dir.path());
    let (started, release, blocker_script) = gated_blocker();
    let (handle, chat) = spawn_session(
        dir.path().to_path_buf(),
        vec![blocker_script, completed_text("from-skill")],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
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
    let placeholder = "[Image: a.png]";
    let prefix = "/skills review ";
    let edited = format!("{prefix}{placeholder} notes");
    let start = prefix.len();
    let end = start + placeholder.len();
    let span = ImageSpan {
        id: "img-skill".into(),
        start,
        end,
        placeholder: placeholder.into(),
        image: ImageRef::path("/tmp/a.png"),
    };
    assert_eq!(&edited[start..end], placeholder);
    let skill = send_skill(&handle, "skill", "/skills review look", Vec::new());
    wait_queue(&mut events, |running, queued| {
        running.as_deref() == Some("block") && queued.len() == 1 && queued[0].prompt_id == "skill"
    })
    .await;
    handle.send(SessionCommand::QueueBeginEdit {
        prompt_id: "skill".into(),
    });
    handle.send(SessionCommand::QueueEdit {
        prompt_id: "skill".into(),
        text: edited.clone(),
        image_spans: vec![span],
        drain: false,
    });
    let (_, rows) = wait_queue(&mut events, |running, queued| {
        running.as_deref() == Some("block") && queued.len() == 1 && queued[0].text == edited
    })
    .await;
    assert_eq!(rows[0].kind, shell::QueuedKind::Skill);
    assert_eq!(rows[0].text, edited);
    release.notify_one();
    assert!(matches!(
        outcome_within(blocker, "blocker").await,
        TurnOutcome::Completed { .. }
    ));
    let skill_outcome = outcome_within(skill, "edited skill").await;
    assert!(
        matches!(skill_outcome, TurnOutcome::Completed { .. }),
        "{skill_outcome:?}"
    );
    let items = chat.items().await.unwrap();
    let user = skill_user(&items);
    let invocation = user.skill_invocation.as_ref().expect("skill invocation");
    assert_eq!(invocation.name, "review");
    assert_eq!(invocation.original_input, edited);
    assert!(
        !user.content.contains("[Image:"),
        "skill args must drop the image placeholder: {}",
        user.content
    );
    assert!(
        user.content.contains("Arguments: notes"),
        "{}",
        user.content
    );
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn rewind_had_images_follows_user_item_not_placeholder_text() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("session.jsonl");
    let image_dir = chat::image_dir_for(&session_path);
    let (handle, _chat) = spawn_session(
        dir.path().to_path_buf(),
        vec![completed_text("from-image"), completed_text("from-text")],
    )
    .await;
    std::fs::create_dir_all(&image_dir).unwrap();
    let kept = image_dir.join("keep.bin");
    std::fs::write(&kept, b"png").unwrap();

    let image = send_prompt(
        &handle,
        "img",
        PROMPT_TEXT,
        vec![attached_span()],
        FollowUpRoute::Queue,
    );
    assert!(matches!(
        outcome_within(image, "image turn").await,
        TurnOutcome::Completed { .. }
    ));
    let plain_text = "[Image: a.png] plain";
    let plain = send_prompt(
        &handle,
        "plain",
        plain_text,
        Vec::new(),
        FollowUpRoute::Queue,
    );
    assert!(matches!(
        outcome_within(plain, "plain turn").await,
        TurnOutcome::Completed { .. }
    ));

    let text_report = rewind_target(&handle, Some(2)).await;
    assert_eq!(text_report.message, "rewound");
    assert_eq!(text_report.prompt_text.as_deref(), Some(plain_text));
    assert!(!text_report.had_images);
    assert!(
        kept.is_file(),
        "rewind must not delete the session image directory"
    );

    let image_report = rewind_target(&handle, Some(1)).await;
    assert_eq!(image_report.message, "rewound");
    assert_eq!(image_report.prompt_text.as_deref(), Some(PROMPT_TEXT));
    assert!(image_report.had_images);
    assert!(
        kept.is_file(),
        "rewind must not delete the session image directory"
    );
    handle.send(SessionCommand::Shutdown);
}
