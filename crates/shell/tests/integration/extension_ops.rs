use crate::temp_session::TempSession;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chat::ChatStateHandle;
use mcp::{fixture_server_bin, McpServerConfig, McpServerStatus};
use protocol::{ApiBackend, ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplerHandle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    AgentHost, ExtensionOperationKind, ExtensionOps, ExtensionServerStatus, FollowUpRoute,
    SessionCommand, SessionEvent, SessionHandle, SessionWiring, TurnOutcome, TurnPreparation,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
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

struct Spawned {
    handle: TempSession,
    ops: ExtensionOps,
    probe: ScriptedProbe,
    events: shell::SessionEventReceiver,
}

async fn spawn_with_ops(
    ops: ExtensionOps,
    sampler: SamplerHandle,
    probe: ScriptedProbe,
) -> Spawned {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring().with_extension_ops(ops.clone()),
    );
    let events = handle.subscribe().unwrap();
    Spawned {
        handle: TempSession::new(handle, dir),
        ops,
        probe,
        events,
    }
}

async fn spawn_hanging() -> Spawned {
    let ops = ExtensionOps::hanging_initialize();
    let (sampler, probe) = scripted_handle(vec![completed_text("should-not-sample")]);
    spawn_with_ops(ops, sampler, probe).await
}

async fn wait_until(pred: impl Fn() -> bool) {
    wait_until_secs(pred, 2).await;
}

async fn wait_until_secs(pred: impl Fn() -> bool, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !pred() {
        if Instant::now() >= deadline {
            panic!("timed out waiting for fixture condition");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn stdio(name: &str) -> McpServerConfig {
    let mut config =
        McpServerConfig::stdio(name, fixture_server_bin().to_string_lossy().into_owned());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
}

fn mcp_servers(
    configs: impl IntoIterator<Item = McpServerConfig>,
) -> BTreeMap<String, McpServerConfig> {
    configs
        .into_iter()
        .map(|config| (config.name.clone(), config))
        .collect()
}

fn status_of(handle: &SessionHandle, name: &str) -> Option<McpServerStatus> {
    handle
        .mcp_status()
        .into_iter()
        .find(|server| server.name == name)
        .map(|server| server.status)
}

async fn spawn_mcp(configs: impl IntoIterator<Item = McpServerConfig>) -> Spawned {
    let (sampler, probe) = scripted_handle(vec![completed_text("unused")]);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring().with_mcp_servers(mcp_servers(configs)),
    );
    let events = handle.subscribe().unwrap();
    Spawned {
        handle: TempSession::new(handle, dir),
        ops: ExtensionOps::disabled(),
        probe,
        events,
    }
}

async fn recv_until(
    events: &mut shell::SessionEventReceiver,
    mut pred: impl FnMut(&SessionEvent) -> bool,
) -> SessionEvent {
    loop {
        let event = timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("timed out waiting for session event")
            .expect("event channel closed");
        if pred(&event) {
            return event;
        }
    }
}

#[tokio::test]
async fn cancel_ends_hanging_initialize_without_user_prompt() {
    let spawned = spawn_hanging().await;
    wait_until(|| {
        spawned.ops.snapshot().status == ExtensionServerStatus::Connecting
            && spawned.ops.snapshot().in_flight == Some(ExtensionOperationKind::Initialize)
    })
    .await;
    assert!(spawned.ops.initialize_started() >= 1);
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx)
        .await
        .expect("cancel ack timed out")
        .expect("cancel ack dropped");

    wait_until(|| spawned.ops.snapshot().in_flight.is_none()).await;
    assert_ne!(
        spawned.ops.snapshot().status,
        ExtensionServerStatus::Connecting
    );
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);
    let items = spawned.handle.items().await.unwrap();
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, protocol::ConversationItem::User(_))),
        "cancel without a user turn must not persist a prompt: {items:?}"
    );
}

#[tokio::test]
async fn shutdown_ends_hanging_initialize_without_user_prompt() {
    let spawned = spawn_hanging().await;
    wait_until(|| spawned.ops.snapshot().in_flight == Some(ExtensionOperationKind::Initialize))
        .await;

    spawned.handle.send(SessionCommand::Shutdown);
    wait_until(|| spawned.ops.snapshot().in_flight.is_none()).await;
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn immediate_prompt_waits_for_in_flight_initialize_instead_of_sampling() {
    let mut spawned = spawn_hanging().await;
    assert_eq!(
        spawned.handle.extension_snapshot().status,
        ExtensionServerStatus::Connecting,
        "handle return must already see Connecting from Initialize-before-recv"
    );
    assert_eq!(
        spawned.handle.extension_snapshot().in_flight,
        Some(ExtensionOperationKind::Initialize)
    );

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    let mut saw_running = false;
    recv_until(&mut spawned.events, |event| {
        if let SessionEvent::PromptQueueState {
            running_prompt_id: Some(id),
            ..
        } = event
        {
            if id == "p1" {
                saw_running = true;
            }
        }
        matches!(
            event,
            SessionEvent::TurnPreparing {
                step: TurnPreparation::WaitForExtensions,
                ..
            }
        )
    })
    .await;
    if !saw_running {
        while let Ok(event) = spawned.events.try_recv() {
            if let SessionEvent::PromptQueueState {
                running_prompt_id: Some(id),
                ..
            } = event
            {
                if id == "p1" {
                    saw_running = true;
                }
            }
        }
    }
    assert!(saw_running, "preparing turn must publish running_prompt_id");
    assert!(spawned.ops.wait_for_extensions_entered() >= 1);
    assert_eq!(spawned.ops.refresh_started(), 0);
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);
    assert_eq!(
        spawned.ops.snapshot().in_flight,
        Some(ExtensionOperationKind::Initialize)
    );
    drop(rx);
    spawned.handle.close().await;
}

#[tokio::test]
async fn cancel_during_turn_preparation_does_not_sample() {
    let mut spawned = spawn_hanging().await;
    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "prep-cancel".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    recv_until(&mut spawned.events, |event| {
        matches!(
            event,
            SessionEvent::TurnPreparing {
                step: TurnPreparation::WaitForExtensions,
                ..
            }
        )
    })
    .await;
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);

    let (ack_tx, ack_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ack_tx,
    });
    timeout(Duration::from_secs(2), ack_rx)
        .await
        .expect("cancel ack timed out")
        .expect("cancel ack dropped");

    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Cancelled => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);
    assert_eq!(
        spawned.ops.snapshot().in_flight,
        Some(ExtensionOperationKind::Initialize),
        "turn cancel during prep must not abort session-level Initialize"
    );
    spawned.handle.close().await;
}

#[tokio::test]
async fn dirty_catalog_with_no_in_flight_refresh_is_started_by_next_turn() {
    let ops = ExtensionOps::enabled();
    let (sampler, probe) = scripted_handle(vec![completed_text("after-refresh")]);
    let mut spawned = spawn_with_ops(ops, sampler, probe).await;

    wait_until(|| spawned.ops.snapshot().in_flight.is_none()).await;
    spawned.ops.mark_dirty();
    assert!(spawned.ops.snapshot().dirty);
    assert_eq!(spawned.ops.refresh_started(), 0);

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "dirty-1".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });

    recv_until(&mut spawned.events, |event| {
        matches!(
            event,
            SessionEvent::TurnPreparing {
                step: TurnPreparation::RefreshCatalog,
                ..
            }
        )
    })
    .await;
    assert!(spawned.ops.refresh_started() >= 1);

    assert_eq!(
        timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
        TurnOutcome::Completed {
            final_text: "after-refresh".into()
        }
    );
    assert!(spawned.probe.submits.load(Ordering::SeqCst) >= 1);
    spawned.handle.close().await;
}

#[tokio::test]
async fn reconnect_during_initialize_is_busy() {
    let spawned = spawn_hanging().await;
    wait_until(|| spawned.ops.snapshot().in_flight == Some(ExtensionOperationKind::Initialize))
        .await;

    let submitted = spawned.handle.submit_reconnect();
    let result = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("reconnect completion timed out")
        .expect("reconnect completion dropped");
    assert_eq!(result, Err("busy".into()));
    assert!(!submitted.operation_id.is_empty());
}

async fn spawn_idle_enabled() -> Spawned {
    let ops = ExtensionOps::enabled();
    let (sampler, probe) = scripted_handle(vec![completed_text("unused")]);
    let spawned = spawn_with_ops(ops, sampler, probe).await;
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    spawned
}

#[tokio::test]
async fn idle_reconnect_clears_in_flight() {
    let spawned = spawn_idle_enabled().await;
    assert_eq!(
        spawned.handle.extension_snapshot().status,
        ExtensionServerStatus::Ready
    );

    let submitted = spawned.handle.submit_reconnect();
    let result = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("reconnect completion timed out")
        .expect("reconnect completion dropped");
    assert_eq!(result, Ok(()));
    assert_eq!(
        spawned.handle.extension_snapshot().in_flight,
        None,
        "successful reconnect must clear snapshot in_flight"
    );
}

#[tokio::test]
async fn idle_reload_clears_in_flight() {
    let spawned = spawn_idle_enabled().await;

    let submitted = spawned.handle.submit_reload();
    let result = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("reload completion timed out")
        .expect("reload completion dropped");
    assert_eq!(result, Ok(()));
    assert_eq!(
        spawned.handle.extension_snapshot().in_flight,
        None,
        "successful reload must clear snapshot in_flight"
    );
}

#[tokio::test]
async fn cancelled_refresh_leaves_dirty_so_next_turn_starts_refresh() {
    let ops = ExtensionOps::hanging_refresh();
    let (sampler, probe) = scripted_handle(vec![completed_text("after-refresh")]);
    let mut spawned = spawn_with_ops(ops, sampler, probe).await;

    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    spawned.ops.mark_dirty();
    assert!(spawned.ops.snapshot().dirty);

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "refresh-cancel".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    recv_until(&mut spawned.events, |event| {
        matches!(
            event,
            SessionEvent::TurnPreparing {
                step: TurnPreparation::RefreshCatalog,
                ..
            }
        )
    })
    .await;
    let first_refresh = spawned.ops.refresh_started();
    assert!(first_refresh >= 1);

    let (ack_tx, ack_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ack_tx,
    });
    timeout(Duration::from_secs(2), ack_rx)
        .await
        .expect("cancel ack timed out")
        .expect("cancel ack dropped");
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Cancelled => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert!(
        spawned.ops.snapshot().dirty,
        "cancelled refresh must keep dirty so the next turn can refresh"
    );

    let (tx2, _rx2) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "refresh-again".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx2,
        image_spans: Vec::new(),
    });
    recv_until(&mut spawned.events, |event| {
        matches!(
            event,
            SessionEvent::TurnPreparing {
                step: TurnPreparation::RefreshCatalog,
                ..
            }
        )
    })
    .await;
    assert!(
        spawned.ops.refresh_started() > first_refresh,
        "next turn must start RefreshCatalog after a cancelled refresh"
    );
    spawned.handle.close().await;
}

#[tokio::test]
async fn failed_refresh_leaves_dirty_so_next_turn_starts_refresh() {
    let ops = ExtensionOps::failing_refresh();
    let (sampler, probe) = scripted_handle(vec![completed_text("unused")]);
    let mut spawned = spawn_with_ops(ops, sampler, probe).await;

    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    spawned.ops.mark_dirty();

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "refresh-fail".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    recv_until(&mut spawned.events, |event| {
        matches!(
            event,
            SessionEvent::TurnPreparing {
                step: TurnPreparation::RefreshCatalog,
                ..
            }
        )
    })
    .await;
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Error { message } => assert_eq!(message, "refresh failed"),
        other => panic!("expected refresh failure, got {other:?}"),
    }
    let first_refresh = spawned.ops.refresh_started();
    assert!(
        spawned.ops.snapshot().dirty,
        "failed refresh must keep dirty so the next turn can refresh"
    );

    let (tx2, rx2) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "refresh-fail-2".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx2,
        image_spans: Vec::new(),
    });
    recv_until(&mut spawned.events, |event| {
        matches!(
            event,
            SessionEvent::TurnPreparing {
                step: TurnPreparation::RefreshCatalog,
                ..
            }
        )
    })
    .await;
    assert!(spawned.ops.refresh_started() > first_refresh);
    match timeout(Duration::from_secs(2), rx2).await.unwrap().unwrap() {
        TurnOutcome::Error { message } => assert_eq!(message, "refresh failed"),
        other => panic!("expected refresh failure, got {other:?}"),
    }
    assert!(spawned.ops.snapshot().dirty);
    spawned.handle.close().await;
}

#[tokio::test]
async fn compact_during_initialize_is_busy_and_shutdown_stops_initialize() {
    let spawned = spawn_hanging().await;
    wait_until(|| spawned.ops.snapshot().in_flight == Some(ExtensionOperationKind::Initialize))
        .await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let result = timeout(Duration::from_secs(2), rx)
        .await
        .expect("compact reply timed out")
        .expect("compact reply dropped");
    assert_eq!(result, Err("busy".into()));
    assert_eq!(
        spawned.ops.snapshot().in_flight,
        Some(ExtensionOperationKind::Initialize)
    );
    assert_eq!(
        spawned.ops.snapshot().status,
        ExtensionServerStatus::Connecting
    );

    spawned.handle.send(SessionCommand::Shutdown);
    wait_until(|| spawned.ops.snapshot().in_flight.is_none()).await;
    assert_ne!(
        spawned.ops.snapshot().status,
        ExtensionServerStatus::Ready,
        "shutdown must not commit Initialize Ready"
    );
    assert_ne!(
        spawned.ops.snapshot().status,
        ExtensionServerStatus::Connecting
    );
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rewind_during_initialize_is_busy() {
    let spawned = spawn_hanging().await;
    wait_until(|| spawned.ops.snapshot().in_flight == Some(ExtensionOperationKind::Initialize))
        .await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = timeout(Duration::from_secs(2), rx)
        .await
        .expect("rewind reply timed out")
        .expect("rewind reply dropped");
    assert_eq!(report.message, "busy");
    assert_eq!(
        spawned.ops.snapshot().in_flight,
        Some(ExtensionOperationKind::Initialize)
    );
}

#[tokio::test]
async fn stale_epoch_completion_does_not_commit_ready() {
    let spawned = spawn_hanging().await;
    wait_until(|| {
        spawned.ops.snapshot().status == ExtensionServerStatus::Connecting
            && spawned.ops.snapshot().in_flight == Some(ExtensionOperationKind::Initialize)
    })
    .await;
    let snap = spawned.handle.extension_snapshot();
    let operation_id = snap.operation_id.clone().expect("initialize operation_id");
    let generation_before = snap.generation;

    spawned.handle.send(SessionCommand::ExtensionCompleted {
        operation_id,
        epoch: snap.epoch.saturating_add(1),
        generation: snap.generation,
        kind: ExtensionOperationKind::Initialize,
        result: Ok(()),
        status: ExtensionServerStatus::Ready,
        next_generation: snap.generation.saturating_add(1),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let after = spawned.handle.extension_snapshot();
    assert_eq!(after.status, ExtensionServerStatus::Connecting);
    assert_eq!(after.in_flight, Some(ExtensionOperationKind::Initialize));
    assert_eq!(after.generation, generation_before);
    assert_eq!(after.operation_id, snap.operation_id);

    let (ack_tx, ack_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ack_tx,
    });
    timeout(Duration::from_secs(2), ack_rx)
        .await
        .expect("cancel ack timed out")
        .expect("cancel ack dropped");
    wait_until(|| spawned.ops.snapshot().in_flight.is_none()).await;
    assert_ne!(spawned.ops.snapshot().status, ExtensionServerStatus::Ready);
}

#[tokio::test]
async fn stale_generation_completion_does_not_commit_or_clear_current_op() {
    let spawned = spawn_hanging().await;
    wait_until(|| {
        spawned.ops.snapshot().status == ExtensionServerStatus::Connecting
            && spawned.ops.snapshot().in_flight == Some(ExtensionOperationKind::Initialize)
    })
    .await;
    let snap = spawned.handle.extension_snapshot();
    let operation_id = snap.operation_id.clone().expect("initialize operation_id");

    spawned.handle.send(SessionCommand::ExtensionCompleted {
        operation_id,
        epoch: snap.epoch,
        generation: snap.generation.saturating_add(1),
        kind: ExtensionOperationKind::Initialize,
        result: Ok(()),
        status: ExtensionServerStatus::Ready,
        next_generation: snap.generation.saturating_add(1),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let after = spawned.handle.extension_snapshot();
    assert_eq!(
        after.status,
        ExtensionServerStatus::Connecting,
        "stale generation must not commit Ready"
    );
    assert_eq!(
        after.in_flight,
        Some(ExtensionOperationKind::Initialize),
        "stale generation must not clear the current op"
    );
    assert_eq!(after.generation, snap.generation);
    assert_eq!(after.operation_id, snap.operation_id);

    let (ack_tx, ack_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ack_tx,
    });
    timeout(Duration::from_secs(2), ack_rx)
        .await
        .expect("cancel ack timed out")
        .expect("cancel ack dropped");
    wait_until(|| spawned.ops.snapshot().in_flight.is_none()).await;
    assert_ne!(spawned.ops.snapshot().status, ExtensionServerStatus::Ready);
}

#[tokio::test]
async fn reconnect_named_server_does_not_mark_sibling_connecting() {
    let mut docs = stdio("docs");
    docs.env.insert("LIST_DELAY_MS".into(), "800".into());
    let spawned = spawn_mcp([docs, stdio("files")]).await;
    // MCP publishes server status before the session commits Initialize.
    // An earlier reconnect can receive Busy without ever entering Connecting.
    wait_until_secs(
        || {
            spawned.handle.extension_snapshot().in_flight.is_none()
                && status_of(&spawned.handle, "docs") == Some(McpServerStatus::Ready)
                && status_of(&spawned.handle, "files") == Some(McpServerStatus::Ready)
        },
        8,
    )
    .await;

    let files_before = status_of(&spawned.handle, "files");
    let mut submitted = spawned.handle.submit_mcp_reconnect("docs".into());
    tokio::select! {
        result = &mut submitted.completion => panic!("reconnect completed before Connecting: {result:?}"),
        _ = wait_until_secs(
            || status_of(&spawned.handle, "docs") == Some(McpServerStatus::Connecting),
            2,
        ) => {}
    }
    let files_during = status_of(&spawned.handle, "files");
    assert_eq!(
        files_during, files_before,
        "reconnect docs must leave files at {files_before:?}, got {files_during:?}"
    );
    assert_ne!(
        files_during,
        Some(McpServerStatus::Connecting),
        "sibling files must not flip to Connecting"
    );

    let result = timeout(Duration::from_secs(8), submitted.completion)
        .await
        .expect("reconnect completion timed out")
        .expect("reconnect completion dropped");
    assert_eq!(result, Ok(()));
    assert_eq!(
        status_of(&spawned.handle, "files"),
        Some(McpServerStatus::Ready)
    );
    spawned.handle.close().await;
}

#[tokio::test]
async fn reconnect_unknown_server_does_not_mark_siblings_connecting() {
    let spawned = spawn_mcp([stdio("docs"), stdio("files")]).await;
    wait_until_secs(
        || {
            spawned.handle.extension_snapshot().in_flight.is_none()
                && status_of(&spawned.handle, "docs") == Some(McpServerStatus::Ready)
                && status_of(&spawned.handle, "files") == Some(McpServerStatus::Ready)
        },
        8,
    )
    .await;

    let submitted = spawned.handle.submit_mcp_reconnect("unknown".into());
    let result = timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("reconnect completion timed out")
        .expect("reconnect completion dropped");
    assert!(
        result.is_err(),
        "unknown server reconnect must fail: {result:?}"
    );
    assert_eq!(
        status_of(&spawned.handle, "docs"),
        Some(McpServerStatus::Ready)
    );
    assert_eq!(
        status_of(&spawned.handle, "files"),
        Some(McpServerStatus::Ready)
    );
    spawned.handle.close().await;
}

#[tokio::test]
async fn reconnect_error_redacts_url_query_token_in_receipt_and_event() {
    const SECRET: &str = "SUPERSECRETTOKEN";
    let mut docs = McpServerConfig::http("docs", format!("http://127.0.0.1:1/mcp?token={SECRET}"));
    docs.startup_timeout_sec = 1;
    docs.tool_timeout_sec = 1;
    let mut spawned = spawn_mcp([docs]).await;
    wait_until_secs(
        || {
            spawned.handle.extension_snapshot().in_flight.is_none()
                && spawned.handle.mcp_status().iter().any(|server| {
                    server.name == "docs"
                        && matches!(
                            server.status,
                            McpServerStatus::Failed
                                | McpServerStatus::Stopped
                                | McpServerStatus::AuthRequired
                        )
                })
        },
        8,
    )
    .await;

    let submitted = spawned.handle.submit_mcp_reconnect("docs".into());
    let result = timeout(Duration::from_secs(8), submitted.completion)
        .await
        .expect("reconnect completion timed out")
        .expect("reconnect completion dropped");
    let err = result.expect_err("reconnect to a closed HTTP port must fail");
    assert!(
        !err.contains(SECRET),
        "reconnect receipt leaked secret: {err}"
    );
    assert!(
        (err.contains("?…") || (!err.contains('?') && err.contains("transport error")))
            && !err.contains("token="),
        "reconnect receipt must redact URL query tokens, got {err}"
    );

    let event = recv_until(&mut spawned.events, |event| {
        matches!(
            event,
            SessionEvent::ExtensionOperationUpdated {
                kind: ExtensionOperationKind::Reconnect,
                in_flight: false,
                error: Some(_),
                ..
            }
        )
    })
    .await;
    match event {
        SessionEvent::ExtensionOperationUpdated {
            error: Some(error), ..
        } => {
            assert!(
                !error.contains(SECRET),
                "ExtensionOperationUpdated leaked secret: {error}"
            );
            assert!(
                (error.contains("?…")
                    || (!error.contains('?') && error.contains("transport error")))
                    && !error.contains("token="),
                "ExtensionOperationUpdated must redact URL query tokens, got {error}"
            );
        }
        other => panic!("expected reconnect error event, got {other:?}"),
    }
    spawned.handle.close().await;
}

#[tokio::test]
async fn skills_reload_completion_during_running_turn_does_not_publish_until_idle() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let ops = ExtensionOps::hanging_skills_reload();
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }],
    }]);
    let spawned = spawn_with_ops(ops.clone(), sampler, probe).await;
    let catalog_before = spawned.ops.skills();
    let published_before = spawned.ops.skills_published();

    let submitted = spawned.handle.submit_skills_reload();
    wait_until(|| spawned.ops.skills_reload_started() >= 1).await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "live-turn".into(),
        text: "hello".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn must start sampling while reload is still hanging");

    spawned.ops.release_skills_reload();
    let published_during_turn = timeout(Duration::from_millis(300), async {
        loop {
            if spawned.ops.skills_published() > published_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        published_during_turn.is_err(),
        "reload completion must not publish a catalog to a live turn"
    );
    assert!(
        Arc::ptr_eq(&catalog_before, &spawned.ops.skills()),
        "live turn must keep the catalog snapshot it started with"
    );

    release.notify_one();
    let outcome = timeout(Duration::from_secs(2), rx)
        .await
        .expect("turn completion")
        .expect("turn dropped");
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    wait_until(|| spawned.ops.skills_published() > published_before).await;
    let result = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("reload completion")
        .expect("reload dropped");
    assert_eq!(result, Ok(()));
    assert!(
        !Arc::ptr_eq(&catalog_before, &spawned.ops.skills()),
        "idle actor must apply the held reload"
    );
    spawned.handle.close().await;
}

#[tokio::test]
async fn cancel_during_turn_does_not_publish_held_skills_reload() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let ops = ExtensionOps::hanging_skills_reload();
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }],
    }]);
    let spawned = spawn_with_ops(ops.clone(), sampler, probe).await;
    let published_before = spawned.ops.skills_published();

    let submitted = spawned.handle.submit_skills_reload();
    wait_until(|| spawned.ops.skills_reload_started() >= 1).await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "cancel-turn".into(),
        text: "hello".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn must start sampling");

    spawned.ops.release_skills_reload();
    timeout(Duration::from_millis(200), async {
        loop {
            if spawned.ops.skills_published() > published_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .ok();

    let (cancel_tx, cancel_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack")
        .expect("cancel dropped");
    let outcome = timeout(Duration::from_secs(2), rx)
        .await
        .expect("turn completion")
        .expect("turn dropped");
    assert_eq!(outcome, TurnOutcome::Cancelled);
    let result = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("reload completion")
        .expect("reload dropped");
    assert_eq!(result, Err("cancelled".into()));
    assert_eq!(
        spawned.ops.skills_published(),
        published_before,
        "cancel must not publish a reload that completed during the cancelled turn"
    );
    let _ = release;
    spawned.handle.close().await;
}

#[allow(dead_code)]
fn _submitted_skill_type_exists(skill: shell::SubmittedSkill) {
    let _ = (skill.prompt_id, skill.completion);
}

#[tokio::test]
async fn cancelled_skills_reload_does_not_publish_catalog() {
    let ops = ExtensionOps::hanging_skills_reload();
    let (sampler, probe) = scripted_handle(vec![completed_text("unused")]);
    let spawned = spawn_with_ops(ops.clone(), sampler, probe).await;
    let published_before = spawned.ops.skills_published();

    let submitted = spawned.handle.submit_skills_reload();
    wait_until(|| spawned.ops.skills_reload_started() >= 1).await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx)
        .await
        .expect("cancel ack")
        .expect("cancel dropped");

    spawned.ops.release_skills_reload();
    let result = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("reload completion")
        .expect("reload dropped");
    assert_eq!(result, Err("cancelled".into()));
    assert_eq!(
        spawned.ops.skills_published(),
        published_before,
        "cancelled spawn_blocking result must not publish a catalog"
    );
    spawned.handle.close().await;
}
