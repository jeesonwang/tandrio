use std::sync::Arc;
use std::time::Duration;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{
    AgentHost, SamplerConfig, SessionCommand, SessionEvent, SessionHandle, SessionWiring,
    TurnOutcome,
};
use nanobuild_tools::AtomicPermission;
use nanobuild_types::{ApiBackend, AuthScheme, ConversationResponse, ProviderScope};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;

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

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> SessionHandle {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    std::mem::forget(dir);
    handle
}

async fn prompt(handle: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: id.into(),
        text: text.into(),
        respond_to: tx,
    });
    rx.await.unwrap()
}

#[tokio::test]
async fn turn_end_emits_usage_before_turn_ended() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    let mut saw_usage = false;
    let mut usage_before_end = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        match event {
            SessionEvent::Usage { used_tokens } => {
                assert!(used_tokens > 0);
                saw_usage = true;
            }
            SessionEvent::TurnEnded { .. } => {
                usage_before_end = saw_usage;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_usage, "expected Usage");
    assert!(usage_before_end, "Usage must precede TurnEnded");
}

#[tokio::test]
async fn get_items_returns_system_and_user() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let _ = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    let items = handle.items().await.expect("items");
    assert!(items
        .iter()
        .any(|item| matches!(item, nanobuild_types::ConversationItem::User(_))));
}

#[tokio::test]
async fn get_items_answers_while_turn_hangs() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handle = spawn_session(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("later", vec![]),
        }],
    }])
    .await;
    let _ = handle.subscribe().unwrap();
    let (tx, _rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "hang".into(),
        text: "wait".into(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");
    let items = timeout(Duration::from_secs(1), handle.items())
        .await
        .expect("GetItems must not wait for the turn")
        .expect("items ok");
    assert!(!items.is_empty());
    release.notify_one();
}

#[tokio::test]
async fn compact_success_emits_usage() {
    let scripts = vec![
        completed_text("a"),
        completed_text("b"),
        completed_text("c"),
        completed_text("summary"),
    ];
    let handle = spawn_session(scripts).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "1", "one").await;
    let _ = prompt(&handle, "2", "two").await;
    let _ = prompt(&handle, "3", "three").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact { respond_to: tx });
    let compacted = rx.await.unwrap().expect("compact command");
    assert!(
        compacted,
        "3 user turns with KEEP=2 must compact the middle"
    );
    let mut saw = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        if matches!(event, SessionEvent::Usage { .. }) {
            saw = true;
            break;
        }
    }
    assert!(saw, "compact success must emit Usage");
}

#[tokio::test]
async fn rewind_success_emits_usage() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = rx.await.unwrap();
    assert_eq!(report.message, "rewound");
    let mut saw = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        if matches!(event, SessionEvent::Usage { .. }) {
            saw = true;
            break;
        }
    }
    assert!(saw, "rewind success must emit Usage");
}
