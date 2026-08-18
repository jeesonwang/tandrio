use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::scripted_handle;
use nanobuild_shell::{
    set_stub_hang_drop_probe, AgentHost, HostError, SamplerConfig, SessionCommand, SessionEvent,
    SessionHandle, SubscribeError, TurnOutcome,
};
use nanobuild_tools::AtomicPermission;
use nanobuild_types::{ApiBackend, AuthScheme};

async fn spawn_stub_session() -> SessionHandle {
    spawn_stub_session_with_probe().await.0
}

async fn spawn_stub_session_with_probe() -> (SessionHandle, nanobuild_sampler::ScriptedProbe) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    let (sampler, probe) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        "grok-4".into(),
    );
    std::mem::forget(dir);
    (handle, probe)
}

async fn spawn_stub_session_with_drop_probe(flag: Arc<AtomicBool>) -> SessionHandle {
    set_stub_hang_drop_probe(flag);
    spawn_stub_session().await
}

async fn prompt_and_wait(h: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        respond_to: tx,
    });
    rx.await.unwrap()
}

#[tokio::test]
async fn subscribe_only_once() {
    let h = spawn_stub_session().await;
    assert!(h.subscribe().is_ok());
    assert!(matches!(
        h.subscribe(),
        Err(SubscribeError::AlreadySubscribed)
    ));
}

#[tokio::test]
async fn prompt_returns_completed_and_emits_turn_ended() {
    let h = spawn_stub_session().await;
    let mut ev = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "p1".into(),
        text: "hi".into(),
        respond_to: tx,
    });
    let outcome = rx.await.unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "hi".into()
        }
    );
    let mut ended = 0;
    while let Ok(Some(event)) = timeout(Duration::from_secs(1), ev.recv()).await {
        if let SessionEvent::TurnEnded {
            outcome: TurnOutcome::Completed { final_text },
        } = event
        {
            assert_eq!(final_text, "hi");
            ended += 1;
            break;
        }
    }
    assert_eq!(ended, 1);
}

#[tokio::test]
async fn sequential_turns_reuse_the_single_sampler_subscription() {
    let (h, probe) = spawn_stub_session_with_probe().await;
    let _events = h.subscribe().unwrap();
    prompt_and_wait(&h, "p1", "one").await;
    prompt_and_wait(&h, "p2", "two").await;
    assert_eq!(probe.subscriptions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_without_turn_acks_immediately() {
    let h = spawn_stub_session().await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel { respond_to: tx });
    rx.await.unwrap();
}

#[tokio::test]
async fn turn_panic_becomes_error_outcome() {
    let h = spawn_stub_session().await;
    let mut events = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "panic-1".into(),
        text: "__panic__".into(),
        respond_to: tx,
    });
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Error { message } => assert!(!message.is_empty()),
        other => panic!("{other:?}"),
    }
    let mut ended = 0;
    while let Ok(Some(ev)) = timeout(Duration::from_secs(1), events.recv()).await {
        if matches!(ev, SessionEvent::TurnEnded { .. }) {
            ended += 1;
        }
    }
    assert_eq!(ended, 1);
    let (tx2, rx2) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "after-panic".into(),
        text: "hi".into(),
        respond_to: tx2,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), rx2).await.unwrap().unwrap(),
        TurnOutcome::Completed {
            final_text: "hi".into()
        }
    );
}

#[tokio::test]
async fn shutdown_aborts_running_worker_and_resolves_prompt() {
    let dropped = Arc::new(AtomicBool::new(false));
    let h = spawn_stub_session_with_drop_probe(dropped.clone()).await;
    let mut events = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "hang-1".into(),
        text: "__hang__".into(),
        respond_to: tx,
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    h.send(SessionCommand::Shutdown);
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Error { message } => {
            assert!(message.contains("shut down") || !message.is_empty())
        }
        other => panic!("{other:?}"),
    }
    assert!(dropped.load(Ordering::SeqCst));
    let mut ended = 0;
    while let Ok(Some(ev)) = timeout(Duration::from_millis(200), events.recv()).await {
        if matches!(ev, SessionEvent::TurnEnded { .. }) {
            ended += 1;
        }
    }
    assert_eq!(ended, 1);
}

#[tokio::test]
async fn new_session_reports_resume_open_error() {
    let missing = std::env::temp_dir().join("nanobuild-no-such-session.jsonl");
    let err = AgentHost::new_session(
        std::env::temp_dir(),
        AgentDefinition::builtin(),
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: "k".into(),
            model: "grok-4".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
        },
        Arc::new(AtomicPermission::deny_by_default()),
        Some(missing),
    )
    .await
    .expect_err("missing resume file must be HostError");
    assert!(matches!(
        err,
        HostError::Resume(_) | HostError::Chat(_) | HostError::Io(_)
    ));
}
