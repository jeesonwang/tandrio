use crate::temp_session::retire_test_session;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chat::ChatStateHandle;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ProviderScope, RouteItem,
    ThinkingLevel, ToolCall,
};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::AtomicPermission;

use shell::{AgentHost, PermissionMode, SessionConfigChange, SessionWiring};
use shell::{
    FollowUpRoute, RouteSnapshot, SessionCommand, SessionEvent, SessionHandle, TurnOutcome,
};
use tokio_util::sync::CancellationToken;

fn endpoint(
    backend: ApiBackend,
    model: &str,
    base_url: &str,
    context_window: u64,
    accepts_images: bool,
) -> EndpointUpdate {
    EndpointUpdate {
        base_url: base_url.into(),
        api_key: None,
        api_backend: backend,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        model: model.into(),
        context_window,
        max_completion_tokens: 1024,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
    }
}

fn thinking_map(pairs: &[(ThinkingLevel, &str)]) -> BTreeMap<ThinkingLevel, String> {
    pairs
        .iter()
        .map(|(level, wire)| (*level, (*wire).to_string()))
        .collect()
}

fn route_snapshot(
    route_name: &str,
    endpoint: EndpointUpdate,
    reasoning: bool,
    startup: Option<ThinkingLevel>,
    thinking_map: BTreeMap<ThinkingLevel, String>,
) -> RouteSnapshot {
    RouteSnapshot {
        route_name: route_name.into(),
        model_id: endpoint.model.clone(),
        endpoint,
        reasoning,
        startup_thinking: startup,
        thinking_map,
        parallel_tool_calls: None,
    }
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, Vec::<ToolCall>::new()),
    }])
}

struct Kit {
    handle: SessionHandle,
    probe: ScriptedProbe,
    _dir: tempfile::TempDir,
}

async fn spawn_kit(scripts: Vec<ScriptedResponse>) -> Kit {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    Kit {
        handle,
        probe,
        _dir: dir,
    }
}

async fn prompt(handle: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("prompt timed out")
        .expect("prompt channel")
}

async fn route_rows(handle: &SessionHandle) -> Vec<RouteItem> {
    handle
        .items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Route(route) => Some(route.clone()),
            _ => None,
        })
        .collect()
}

fn route(provider: &str, model: &str) -> RouteSnapshot {
    route_snapshot(
        provider,
        endpoint(
            ApiBackend::ChatCompletions,
            model,
            "https://one.example/v1",
            80000,
            true,
        ),
        true,
        Some(ThinkingLevel::Low),
        thinking_map(&[(ThinkingLevel::Low, "low"), (ThinkingLevel::High, "high")]),
    )
}
async fn submit(kit: &Kit, change: SessionConfigChange) -> Result<shell::CommittedConfig, String> {
    kit.handle
        .submit_config(change, CancellationToken::new())
        .await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configuration_revalidates_catalog_and_keeps_real_snapshot() {
    let kit = spawn_kit(vec![]).await;
    kit.handle
        .replace_routes(vec![route("alpha", "a")], ThinkingLevel::Low)
        .await
        .unwrap();
    let state = submit(
        &kit,
        SessionConfigChange::Route {
            provider: "alpha".into(),
            model: "a".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(state.route.route_name, "alpha");
    assert_eq!(state.context_window, 80000);
    let failed = submit(
        &kit,
        SessionConfigChange::Route {
            provider: "beta".into(),
            model: "a".into(),
        },
    )
    .await;
    assert!(failed.is_err());
    assert_eq!(
        kit.handle.config_snapshot().await.unwrap().route.route_name,
        "alpha"
    );
    assert_eq!(route_rows(&kit.handle).await.len(), 1);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_threshold_rejects_unadvertised_values() {
    let kit = spawn_kit(vec![]).await;
    assert!(submit(&kit, SessionConfigChange::AutoCompactThreshold(11))
        .await
        .is_err());
    assert_eq!(
        submit(&kit, SessionConfigChange::AutoCompactThreshold(90))
            .await
            .unwrap()
            .compact_threshold,
        90
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_config_is_committed_before_ready() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let kit = spawn_kit(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("first", vec![]),
            }],
        },
        completed("second"),
    ])
    .await;
    kit.handle
        .replace_routes(
            vec![route("alpha", "a"), route("beta", "b")],
            ThinkingLevel::Low,
        )
        .await
        .unwrap();
    submit(
        &kit,
        SessionConfigChange::Route {
            provider: "alpha".into(),
            model: "a".into(),
        },
    )
    .await
    .unwrap();
    let mut events = kit.handle.subscribe().unwrap();
    let (prompt_tx, prompt_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "first".into(),
        text: "first".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
    });
    started.notified().await;
    let (config_tx, config_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Route {
            provider: "beta".into(),
            model: "b".into(),
        },
        cancel: CancellationToken::new(),
        respond_to: config_tx,
    });
    let (effort_tx, effort_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Effort(ThinkingLevel::High),
        cancel: CancellationToken::new(),
        respond_to: effort_tx,
    });
    // ReadConfig is a deterministic mailbox fence: the active sampler stays old.
    assert_eq!(
        kit.handle.config_snapshot().await.unwrap().route.model_id,
        "a"
    );
    release.notify_one();
    assert_eq!(config_rx.await.unwrap().unwrap().route.model_id, "b");
    assert_eq!(
        effort_rx.await.unwrap().unwrap().effort,
        Some(ThinkingLevel::High)
    );
    prompt_rx.await.unwrap();
    let mut config_positions = vec![];
    let mut ended = None;
    for i in 0..30 {
        let event = timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            SessionEvent::ConfigCommitted { .. } => config_positions.push(i),
            SessionEvent::TurnEnded { .. } => {
                ended = Some(i);
                break;
            }
            _ => {}
        }
    }
    assert!(config_positions.len() >= 2);
    assert!(*config_positions.last().unwrap() < ended.unwrap());
    prompt(&kit.handle, "second", "second").await;
    let requests = kit.probe.captured_requests();
    assert_eq!(requests[0].model, "a");
    assert_eq!(requests[1].model, "b");
    retire_test_session(&kit.handle).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_configuration_never_changes_state() {
    let kit = spawn_kit(vec![]).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(kit
        .handle
        .submit_config(SessionConfigChange::AutoCompactThreshold(90), cancel)
        .await
        .is_err());
    assert_ne!(
        kit.handle
            .config_snapshot()
            .await
            .unwrap()
            .compact_threshold,
        90
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mode_downgrade_clears_bypass_and_accept_edits() {
    let kit = spawn_kit(vec![]).await;
    submit(
        &kit,
        SessionConfigChange::PermissionMode(PermissionMode::Bypass),
    )
    .await
    .unwrap();
    assert!(kit.handle.permission().bypass());
    submit(
        &kit,
        SessionConfigChange::PermissionMode(PermissionMode::AcceptEdits),
    )
    .await
    .unwrap();
    assert!(!kit.handle.permission().bypass());
    assert!(kit.handle.permission().accept_edits());
    submit(
        &kit,
        SessionConfigChange::PermissionMode(PermissionMode::Default),
    )
    .await
    .unwrap();
    assert!(!kit.handle.permission().bypass());
    assert!(!kit.handle.permission().accept_edits());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mode_changes_at_next_permission_boundary_without_completing_turn() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let kit = spawn_kit(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }],
    }])
    .await;
    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "live".into(),
        text: "live".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    started.notified().await;
    let result = timeout(
        Duration::from_millis(500),
        submit(
            &kit,
            SessionConfigChange::PermissionMode(PermissionMode::AcceptEdits),
        ),
    )
    .await;
    release.notify_one();
    rx.await.unwrap();
    assert!(
        result.is_ok(),
        "mode cannot wait for the current turn or its pending permission to finish"
    );
    assert!(kit.handle.permission().accept_edits());
    retire_test_session(&kit.handle).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_append_failure_keeps_previous_value_without_success_event() {
    let kit = spawn_kit(vec![]).await;
    kit.handle
        .replace_routes(vec![route("alpha", "a")], ThinkingLevel::Low)
        .await
        .unwrap();
    let before = kit.handle.config_snapshot().await.unwrap();
    chat::persist_fault::fail_atomic_replace_for(kit.handle.session_path());
    let failed = submit(
        &kit,
        SessionConfigChange::Route {
            provider: "alpha".into(),
            model: "a".into(),
        },
    )
    .await;
    assert_eq!(failed.unwrap_err(), "route save failed");
    let after = kit.handle.config_snapshot().await.unwrap();
    assert_eq!(before.route.model_id, after.route.model_id);
    assert_eq!(before.context_window, after.context_window);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_and_threshold_are_durably_saved_before_success() {
    let kit = spawn_kit(vec![]).await;
    submit(
        &kit,
        SessionConfigChange::PermissionMode(PermissionMode::AcceptEdits),
    )
    .await
    .unwrap();
    submit(&kit, SessionConfigChange::AutoCompactThreshold(90))
        .await
        .unwrap();
    let bytes = std::fs::read(kit.handle.session_path().with_extension("config.json")).unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(stored["compact_threshold"], 90);
    assert_eq!(stored["mode"], "AcceptEdits");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_route_revalidates_catalog_and_cancellation_at_commit() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let kit = spawn_kit(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }],
    }])
    .await;
    kit.handle
        .replace_routes(
            vec![route("alpha", "a"), route("beta", "b")],
            ThinkingLevel::Low,
        )
        .await
        .unwrap();
    submit(
        &kit,
        SessionConfigChange::Route {
            provider: "alpha".into(),
            model: "a".into(),
        },
    )
    .await
    .unwrap();
    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "live".into(),
        text: "live".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    started.notified().await;
    let (stale_tx, stale_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Route {
            provider: "beta".into(),
            model: "b".into(),
        },
        cancel: CancellationToken::new(),
        respond_to: stale_tx,
    });
    let cancel = CancellationToken::new();
    let (cancel_tx, cancel_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Effort(ThinkingLevel::High),
        cancel: cancel.clone(),
        respond_to: cancel_tx,
    });
    kit.handle
        .replace_routes(vec![route("alpha", "a")], ThinkingLevel::Low)
        .await
        .unwrap();
    cancel.cancel();
    release.notify_one();
    assert_eq!(stale_rx.await.unwrap().unwrap_err(), "unknown model");
    assert_eq!(cancel_rx.await.unwrap().unwrap_err(), "cancelled");
    rx.await.unwrap();
    let final_state = kit.handle.config_snapshot().await.unwrap();
    assert_eq!(final_state.route.model_id, "a");
    assert_eq!(final_state.effort, Some(ThinkingLevel::Low));
    retire_test_session(&kit.handle).await;
}

struct PausedRouteWriter {
    started: Arc<Notify>,
    release: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    passed: bool,
    pause_model: Option<&'static str>,
}
impl tokio::io::AsyncWrite for PausedRouteWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if !self.passed
            && String::from_utf8_lossy(bytes).contains("\"type\":\"route\"")
            && self.pause_model.is_none_or(|model| {
                String::from_utf8_lossy(bytes).contains(&format!("\"model\":\"{model}\""))
            })
        {
            self.started.notify_one();
            if self.release.as_mut().poll(cx).is_pending() {
                return std::task::Poll::Pending;
            }
            self.passed = true;
        }
        std::task::Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_configuration_writer_does_not_block_cancel_control() {
    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let chat = ChatStateHandle::spawn_with_writer(
        dir.path().join("test.jsonl"),
        PausedRouteWriter {
            started: started.clone(),
            release: Box::pin(release.clone().notified_owned()),
            passed: false,
            pause_model: None,
        },
        "sys".into(),
    )
    .await
    .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    handle
        .replace_routes(vec![route("alpha", "a")], ThinkingLevel::Low)
        .await
        .unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Route {
            provider: "alpha".into(),
            model: "a".into(),
        },
        cancel: CancellationToken::new(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let (cancel_tx, cancel_rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let cancelled = timeout(Duration::from_millis(500), cancel_rx).await;
    release.notify_one();
    rx.await.unwrap().unwrap();
    assert!(cancelled.is_ok(), "cancel control waits for config writer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_permission_and_threshold_restore_on_new_actor() {
    let kit = spawn_kit(vec![]).await;
    submit(
        &kit,
        SessionConfigChange::PermissionMode(PermissionMode::AcceptEdits),
    )
    .await
    .unwrap();
    submit(&kit, SessionConfigChange::AutoCompactThreshold(90))
        .await
        .unwrap();
    let path = kit.handle.session_path().to_path_buf();
    kit.handle.shutdown().await.unwrap();
    kit.handle.shutdown_history().await.unwrap();
    let Kit {
        handle, _dir: dir, ..
    } = kit;
    drop(handle);
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let resumed = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    let state = resumed.config_snapshot().await.unwrap();
    assert_eq!(state.mode, PermissionMode::AcceptEdits);
    assert_eq!(state.compact_threshold, 90);
    assert!(resumed.permission().accept_edits());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_save_failure_keeps_previous_runtime_and_returns_error() {
    let kit = spawn_kit(vec![]).await;
    std::fs::create_dir(kit.handle.session_path().with_extension("config.json")).unwrap();
    assert_eq!(
        submit(
            &kit,
            SessionConfigChange::PermissionMode(PermissionMode::Bypass)
        )
        .await
        .unwrap_err(),
        "configuration save failed"
    );
    assert_eq!(
        kit.handle.config_snapshot().await.unwrap().mode,
        PermissionMode::Default
    );
    assert!(!kit.handle.permission().bypass());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sidecar_writer_pause_still_services_cancel() {
    let kit = spawn_kit(vec![]).await;
    let pause =
        shell::config_save_fault::pause_before_rename(kit.handle.session_path().to_path_buf());
    let (tx, rx) = oneshot::channel();
    kit.handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::PermissionMode(PermissionMode::AcceptEdits),
        cancel: CancellationToken::new(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), pause.wait_entered())
        .await
        .unwrap();
    let (cancel_tx, cancel_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let result = timeout(Duration::from_millis(200), cancel_rx).await;
    pause.release();
    rx.await.unwrap().unwrap();
    assert!(
        result.is_ok(),
        "sidecar write/fsync must not block cancellation control"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_rename_sync_failure_reports_committed_state_consistently() {
    let kit = spawn_kit(vec![]).await;
    shell::config_save_fault::fail_directory_sync(kit.handle.session_path().to_path_buf());
    let result = submit(
        &kit,
        SessionConfigChange::PermissionMode(PermissionMode::AcceptEdits),
    )
    .await;
    assert!(result.is_err());
    let disk: serde_json::Value = serde_json::from_slice(
        &std::fs::read(kit.handle.session_path().with_extension("config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(disk["mode"], "AcceptEdits");
    assert_eq!(
        kit.handle.config_snapshot().await.unwrap().mode,
        PermissionMode::AcceptEdits,
        "rename is the commit point; runtime must match restart state after directory sync failure"
    );
    assert!(result.unwrap_err().contains("committed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn config_arriving_during_writer_pause_precedes_next_queued_worker() {
    let dir = tempfile::tempdir().unwrap();
    let writer_started = Arc::new(Notify::new());
    let writer_release = Arc::new(Notify::new());
    let chat = ChatStateHandle::spawn_with_writer(
        dir.path().join("test.jsonl"),
        PausedRouteWriter {
            started: writer_started.clone(),
            release: Box::pin(writer_release.clone().notified_owned()),
            passed: false,
            pause_model: Some("b"),
        },
        "sys".into(),
    )
    .await
    .unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("first", vec![]),
            }],
        },
        completed("second"),
    ]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    handle
        .replace_routes(
            vec![route("alpha", "a"), route("beta", "b")],
            ThinkingLevel::Low,
        )
        .await
        .unwrap();
    handle.set_route("alpha".into(), "a".into()).await.unwrap();
    let (first_tx, first_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "first".into(),
        text: "first".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: first_tx,
    });
    started.notified().await;
    let (route_tx, route_rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Route {
            provider: "beta".into(),
            model: "b".into(),
        },
        cancel: CancellationToken::new(),
        respond_to: route_tx,
    });
    let (next_tx, next_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "next".into(),
        text: "next".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: next_tx,
    });
    handle.config_snapshot().await.unwrap();
    release.notify_one();
    timeout(Duration::from_secs(3), writer_started.notified())
        .await
        .unwrap();
    let (effort_tx, effort_rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Effort(ThinkingLevel::High),
        cancel: CancellationToken::new(),
        respond_to: effort_tx,
    });
    handle.config_snapshot().await.unwrap();
    writer_release.notify_one();
    timeout(Duration::from_secs(5), route_rx)
        .await
        .expect("route_rx timed out")
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), first_rx)
        .await
        .expect("first_rx timed out")
        .unwrap();
    timeout(Duration::from_secs(5), next_rx)
        .await
        .expect("next_rx timed out")
        .unwrap();
    timeout(Duration::from_secs(5), effort_rx)
        .await
        .expect("effort_rx timed out")
        .unwrap()
        .unwrap();
    assert_eq!(
        probe.captured_requests()[1].reasoning,
        protocol::ReasoningRequest::Effort("high".into()),
        "a request admitted during writer wait must commit before next queued worker snapshots effort"
    );
    retire_test_session(&handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delete_during_committing_sidecar_removes_session_and_answers_success() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let kit = spawn_kit(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }],
    }])
    .await;
    let path = kit.handle.session_path().to_path_buf();
    let (prompt_tx, prompt_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "first".into(),
        text: "first".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
    });
    started.notified().await;
    let pause = shell::config_save_fault::pause_before_rename(path.clone());
    let (config_tx, config_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::AutoCompactThreshold(90),
        cancel: CancellationToken::new(),
        respond_to: config_tx,
    });
    kit.handle.config_snapshot().await.unwrap();
    release.notify_one();
    timeout(Duration::from_secs(2), pause.wait_entered())
        .await
        .unwrap();
    let (delete_tx, delete_rx) = oneshot::channel();
    kit.handle.send(SessionCommand::Delete {
        respond_to: delete_tx,
    });
    kit.handle.config_snapshot().await.unwrap(); // IO control fence proves Delete was consumed.
    pause.release();
    config_rx.await.unwrap().unwrap();
    prompt_rx.await.unwrap();
    let deleted = timeout(Duration::from_secs(3), delete_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        deleted.is_ok(),
        "Delete must retain its reply and full intent through CommittingConfig: {deleted:?}"
    );
    assert!(
        !path.exists(),
        "Delete must remove JSONL rather than merely shut down"
    );
    assert!(
        !path.with_extension("config.json").exists(),
        "Delete must remove committed config sidecar"
    );
}

#[tokio::test]
async fn config_notification_is_funded_before_the_permission_side_effect() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let budget = protocol::ContentBudget::new(4096, 2 * 1024 * 1024);
    let processing = shell::EventProcessingAdmission::new(budget.clone(), |event, _| {
        shell::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: if matches!(event, SessionEvent::ConfigCommitted { .. }) {
                1024
            } else {
                0
            },
            retained_growth: 0,
        }
    })
    .unwrap();
    let disabled = Arc::new(std::sync::Mutex::new(
        std::collections::BTreeSet::<String>::new(),
    ));
    let reader = disabled.clone();
    let permission = Arc::new(AtomicPermission::deny_by_default());
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_owned(),
        sampler,
        chat,
        permission.clone(),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        ))
        .with_delivery_policy(shell::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            processing.clone(),
        ))
        .with_disabled_providers(move |visit| visit(&reader.lock().unwrap())),
    );
    let provider_id = handle.config_snapshot().await.unwrap().route.route_name;
    let mut events = handle.subscribe().unwrap();
    while events.try_recv().is_ok() {
        events.finish_write();
    }
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::PermissionMode(PermissionMode::Bypass),
        cancel: CancellationToken::new(),
        respond_to: tx,
    });
    assert!(timeout(Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap()
        .is_err());
    let changed = tools::PermissionHandle::bypass(permission.as_ref());
    let persisted = path.with_extension("config.json").exists();
    drop(pressure);
    assert!(
        !changed && !persisted,
        "Budget rejection happened after permission/config changed"
    );
    let pause = shell::config_save_fault::pause_before_rename(path.clone());
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::PermissionMode(PermissionMode::AcceptEdits),
        cancel: CancellationToken::new(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), pause.wait_entered())
        .await
        .unwrap();
    // The source and notification already own their quota. A later directory
    // change must not make this operation clone an unbounded fresh view.
    disabled.lock().unwrap().insert(provider_id.clone());
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    pause.release();
    let committed = timeout(Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(committed.mode, PermissionMode::AcceptEdits);
    assert!(committed.unavailable_providers.is_empty());
    let mut first_notification = false;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::ConfigCommitted { config } = event {
            assert_eq!(config.mode, PermissionMode::AcceptEdits);
            assert!(config.unavailable_providers.is_empty());
            first_notification = true;
        }
        events.finish_write();
    }
    assert!(
        first_notification,
        "prepared config notification needs no new quota after commit"
    );
    drop(pressure);
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::Catalog { routes: vec![] },
        cancel: CancellationToken::new(),
        respond_to: tx,
    });
    let catalog = timeout(Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(catalog.unavailable_providers.contains(&provider_id));
    let (done, reply) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "disabled-after-config".into(),
        text: "must not sample".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: done,
        accepted_to: None,
        client_submission: None,
    });
    assert!(
        matches!(timeout(Duration::from_secs(2), reply).await.unwrap().unwrap(), TurnOutcome::Error { message } if message == "provider is disabled")
    );
    handle.shutdown().await.unwrap();
    drop(events);
    drop(handle);
    drop(processing);
    assert!(
        !changed && !persisted,
        "Budget rejection happened after permission/config changed"
    );
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_endpoint_config_notification_reports_the_actual_retained_capabilities() {
    let kit = spawn_kit(vec![]).await;
    kit.handle
        .replace_routes(vec![route("alpha", "a")], ThinkingLevel::Low)
        .await
        .unwrap();
    submit(
        &kit,
        SessionConfigChange::Route {
            provider: "alpha".into(),
            model: "a".into(),
        },
    )
    .await
    .unwrap();
    submit(&kit, SessionConfigChange::Effort(ThinkingLevel::High))
        .await
        .unwrap();
    let mut changed_catalog = route("alpha", "a");
    changed_catalog.reasoning = false;
    changed_catalog.thinking_map.clear();
    submit(
        &kit,
        SessionConfigChange::Catalog {
            routes: vec![changed_catalog],
        },
    )
    .await
    .unwrap();
    let announced = submit(
        &kit,
        SessionConfigChange::Route {
            provider: "alpha".into(),
            model: "a".into(),
        },
    )
    .await
    .unwrap();
    let actual = kit.handle.config_snapshot().await.unwrap();
    assert_eq!(
        announced.effort, actual.effort,
        "same-endpoint commit must not predict a capability replacement that the actor never made"
    );
    assert_eq!(announced.route.thinking_map, actual.route.thinking_map);
    assert_eq!(announced.route.reasoning, actual.route.reasoning);
    kit.handle.shutdown().await.unwrap();
}
