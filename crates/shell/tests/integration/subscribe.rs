use crate::temp_session::TempSession;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;

use chat::ChatStateHandle;
use protocol::{ApiBackend, AuthScheme, ConversationResponse, ProviderScope};
use sampler::derive_provider_scope;
use sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    AgentHost, FollowUpRoute, HostError, SamplerConfig, SessionCommand, SessionEvent,
    SessionHandle, SessionWiring, SubscribeError, TurnOutcome,
};
use tools::AtomicPermission;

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

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> (TempSession, ScriptedProbe) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    (TempSession::new(handle, dir), probe)
}

async fn spawn_stub_session() -> TempSession {
    spawn_session(vec![]).await.0
}

async fn prompt_and_wait(h: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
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
    let (h, _) = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "hi").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "hi".into()
        }
    );
    let mut ended = None;
    while let Ok(Some(event)) = timeout(Duration::from_secs(1), ev.recv()).await {
        if let SessionEvent::TurnEnded {
            prompt_id,
            outcome: TurnOutcome::Completed { .. },
            ..
        } = event
        {
            ended = Some(prompt_id);
            break;
        }
    }
    assert_eq!(ended.as_deref(), Some("p1"));
}

#[tokio::test]
async fn sequential_turns_reuse_the_single_sampler_subscription() {
    let (h, probe) = spawn_session(vec![completed_text("one"), completed_text("two")]).await;
    let _events = h.subscribe().unwrap();
    assert_eq!(
        prompt_and_wait(&h, "p1", "ignored").await,
        TurnOutcome::Completed {
            final_text: "one".into()
        }
    );
    assert_eq!(
        prompt_and_wait(&h, "p2", "ignored").await,
        TurnOutcome::Completed {
            final_text: "two".into()
        }
    );
    assert_eq!(probe.subscriptions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_without_turn_acks_immediately() {
    let h = spawn_stub_session().await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: tx,
    });
    rx.await.unwrap();
}

#[tokio::test]
async fn shutdown_aborts_running_worker_and_resolves_prompt() {
    let (h, probe) = spawn_session(vec![ScriptedResponse::HangUntilCancel]).await;
    let mut events = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "hang-1".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    h.send(SessionCommand::Shutdown);
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Error { .. } | TurnOutcome::Cancelled => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    let mut ended = 0;
    while let Ok(Some(ev)) = timeout(Duration::from_millis(200), events.recv()).await {
        if matches!(ev, SessionEvent::TurnEnded { .. }) {
            ended += 1;
        }
    }
    assert_eq!(ended, 1);
}

#[tokio::test]
async fn shutdown_fails_queued_prompt_with_cancelled() {
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let (h, _) = spawn_session(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("one", vec![]),
        }],
    }])
    .await;
    let _events = h.subscribe().unwrap();
    let (a_tx, a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");
    let (b_tx, b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.send(SessionCommand::Shutdown);
    assert_eq!(
        timeout(Duration::from_secs(2), b_rx)
            .await
            .expect("B oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    match timeout(Duration::from_secs(2), a_rx)
        .await
        .expect("A oneshot timed out")
        .unwrap()
    {
        TurnOutcome::Error { .. } | TurnOutcome::Cancelled => {}
        other => panic!("{other:?}"),
    }
    let _ = release;
}

#[tokio::test]
async fn new_session_reports_resume_open_error() {
    let workspace = tempfile::tempdir().unwrap();
    let missing = workspace.path().join("missing.jsonl");
    let err = AgentHost::new_session(
        workspace.path().to_path_buf(),
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("k".into()),
            model: "gpt-5".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: 256_000,
            context_window_overridden: true,
            max_completion_tokens: 8_192,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope: derive_provider_scope(
                ApiBackend::ChatCompletions,
                None,
                "gpt-5",
                "https://example.invalid/v1",
            )
            .unwrap(),
        },
        Arc::new(AtomicPermission::deny_by_default()),
        Some(missing),
        test_wiring(),
    )
    .await
    .expect_err("missing resume file must be HostError");
    assert!(matches!(
        err,
        HostError::Resume(_) | HostError::Chat(_) | HostError::Io(_)
    ));
}
