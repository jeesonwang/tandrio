use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent::AgentDefinition;
use chat::ChatStateHandle;
use mcp::{fixture_server_bin, McpServerConfig, McpServerStatus, SESSION_STARTUP_DEADLINE_SECS};
use protocol::{ApiBackend, ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplerHandle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    AgentHost, ExtensionOperationKind, ExtensionOps, ExtensionServerStatus, FollowUpRoute,
    SessionCommand, SessionEvent, SessionHandle, SessionWiring, TurnOutcome, TurnPreparation,
};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{AtomicPermission, ToolBridge};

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

fn stdio(name: &str) -> McpServerConfig {
    let mut config =
        McpServerConfig::stdio(name, fixture_server_bin().to_string_lossy().into_owned());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
}

fn servers(
    configs: impl IntoIterator<Item = McpServerConfig>,
) -> BTreeMap<String, McpServerConfig> {
    configs
        .into_iter()
        .map(|config| (config.name.clone(), config))
        .collect()
}

struct Spawned {
    handle: SessionHandle,
    probe: ScriptedProbe,
    events: shell::SessionEventReceiver,
}

async fn spawn_with(
    mcp_servers: BTreeMap<String, McpServerConfig>,
    sampler: SamplerHandle,
    probe: ScriptedProbe,
) -> Spawned {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::mem::forget(dir);
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring().with_mcp_servers(mcp_servers),
    );
    let events = handle.subscribe().unwrap();
    Spawned {
        handle,
        probe,
        events,
    }
}

async fn wait_until(pred: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !pred() {
        if Instant::now() >= deadline {
            panic!("timed out waiting for session condition");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn recv_until(
    events: &mut shell::SessionEventReceiver,
    mut pred: impl FnMut(&SessionEvent) -> bool,
) -> SessionEvent {
    loop {
        let event = timeout(Duration::from_secs(8), events.recv())
            .await
            .expect("timed out waiting for session event")
            .expect("event channel closed");
        if pred(&event) {
            return event;
        }
    }
}

#[tokio::test]
async fn handle_return_is_connecting_before_any_prompt() {
    let mut hang = stdio("stuck");
    hang.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    hang.startup_timeout_sec = 60;
    let (sampler, probe) = scripted_handle(vec![completed_text("unused")]);
    let spawned = spawn_with(servers([hang]), sampler, probe).await;
    let snap = spawned.handle.extension_snapshot();
    assert!(
        matches!(
            snap.status,
            ExtensionServerStatus::Connecting
                | ExtensionServerStatus::Ready
                | ExtensionServerStatus::Failed
        ),
        "{snap:?}"
    );
    assert_eq!(snap.in_flight, Some(ExtensionOperationKind::Initialize));
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn immediate_prompt_waits_for_initialize_instead_of_sampling() {
    let mut hang = stdio("stuck");
    hang.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    hang.startup_timeout_sec = 60;
    let (sampler, probe) = scripted_handle(vec![completed_text("should-not-sample")]);
    let mut spawned = spawn_with(servers([hang]), sampler, probe).await;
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
    drop(rx);
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn cancel_hanging_initialize_without_prompt() {
    let mut hang = stdio("stuck");
    hang.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    hang.startup_timeout_sec = 60;
    let (sampler, probe) = scripted_handle(vec![completed_text("later")]);
    let spawned = spawn_with(servers([hang]), sampler, probe).await;
    wait_until(|| {
        spawned.handle.extension_snapshot().in_flight == Some(ExtensionOperationKind::Initialize)
    })
    .await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), rx)
        .await
        .expect("cancel ack")
        .expect("ack dropped");
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);

    let (sampler2, probe2) = scripted_handle(vec![completed_text("resumed")]);
    let _ = (sampler2, probe2);
    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "after-cancel".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    let outcome = timeout(Duration::from_secs(5), rx)
        .await
        .expect("resume prompt")
        .expect("prompt dropped");
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "later".into()
        }
    );
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn cancel_during_prepare_does_not_sample_and_queued_prompt_does_not_start() {
    let mut hang = stdio("stuck");
    hang.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    hang.startup_timeout_sec = 60;
    let (sampler, probe) = scripted_handle(vec![completed_text("resume")]);
    let mut spawned = spawn_with(servers([hang]), sampler, probe).await;
    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "prep".into(),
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
    let (queued_tx, queued_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "queued".into(),
        text: "queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: queued_tx,
        image_spans: Vec::new(),
    });
    let (ack_tx, ack_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ack_tx,
    });
    timeout(Duration::from_secs(3), ack_rx)
        .await
        .expect("cancel ack")
        .expect("ack dropped");
    match timeout(Duration::from_secs(3), rx).await.unwrap().unwrap() {
        TurnOutcome::Cancelled => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    match timeout(Duration::from_secs(3), queued_rx)
        .await
        .unwrap()
        .unwrap()
    {
        TurnOutcome::Cancelled => {}
        other => panic!("queued prompt must not start, got {other:?}"),
    }
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);

    let (ack_tx, ack_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ack_tx,
    });
    timeout(Duration::from_secs(3), ack_rx)
        .await
        .expect("initialize cancel ack")
        .expect("ack dropped");
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "resume".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    let outcome = timeout(Duration::from_secs(5), rx)
        .await
        .expect("resume")
        .expect("dropped");
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "resume".into()
        }
    );
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn cancel_hanging_list_changed_refresh() {
    let mut hang = stdio("docs");
    hang.env
        .insert("FIXTURE_MODE".into(), "hang_refresh".into());
    let (sampler, probe) = scripted_handle(vec![completed_text("after-refresh")]);
    let mut spawned = spawn_with(servers([hang]), sampler, probe).await;
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    wait_until(|| spawned.handle.extension_snapshot().dirty).await;
    let generation = spawned.handle.extension_snapshot().generation;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "refresh".into(),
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
    let (ack_tx, ack_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ack_tx,
    });
    timeout(Duration::from_secs(3), ack_rx)
        .await
        .expect("cancel ack")
        .expect("ack dropped");
    match timeout(Duration::from_secs(3), rx).await.unwrap().unwrap() {
        TurnOutcome::Cancelled => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);
    assert!(spawned.handle.extension_snapshot().dirty);
    assert_eq!(spawned.handle.extension_snapshot().generation, generation);

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "resume".into(),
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
    assert_eq!(
        timeout(Duration::from_secs(8), rx).await.unwrap().unwrap(),
        TurnOutcome::Completed {
            final_text: "after-refresh".into()
        }
    );
    assert!(spawned.handle.extension_snapshot().generation > generation);
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn notify_during_refresh_does_not_block_sampling() {
    let mut changed = stdio("docs");
    changed
        .env
        .insert("FIXTURE_MODE".into(), "notify_during_refresh".into());
    let (sampler, probe) = scripted_handle(vec![completed_text("sampled")]);
    let mut spawned = spawn_with(servers([changed]), sampler, probe).await;
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    wait_until(|| spawned.handle.extension_snapshot().dirty).await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "notify".into(),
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
    assert_eq!(
        timeout(Duration::from_secs(8), rx)
            .await
            .expect("continuous list_changed must not stall prepare_turn")
            .expect("dropped"),
        TurnOutcome::Completed {
            final_text: "sampled".into()
        }
    );
    assert!(
        spawned.probe.submits.load(Ordering::SeqCst) >= 1,
        "model request count must be > 0 after a bounded catalog refresh"
    );
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn next_prompt_after_idle_dirty_refreshes_generation() {
    let mut changed = stdio("docs");
    changed
        .env
        .insert("FIXTURE_MODE".into(), "list_changed".into());
    let (sampler, probe) = scripted_handle(vec![completed_text("after-refresh")]);
    let mut spawned = spawn_with(servers([changed]), sampler, probe).await;
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    wait_until(|| spawned.handle.mcp_snapshot().is_some()).await;
    let before = spawned
        .handle
        .mcp_snapshot()
        .expect("runtime snapshot")
        .generation;
    wait_until(|| spawned.handle.extension_snapshot().dirty).await;
    let held_generation = spawned.handle.extension_snapshot().generation;
    assert_eq!(held_generation, before);

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "dirty".into(),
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
    assert_eq!(
        timeout(Duration::from_secs(8), rx).await.unwrap().unwrap(),
        TurnOutcome::Completed {
            final_text: "after-refresh".into()
        }
    );
    let after = spawned
        .handle
        .mcp_snapshot()
        .expect("runtime snapshot")
        .generation;
    assert!(
        after > before,
        "refresh must bump generation {before} -> {after}"
    );
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn failed_refresh_removes_that_server_and_keeps_others() {
    let mut failing = stdio("docs");
    failing
        .env
        .insert("FIXTURE_MODE".into(), "fail_refresh".into());
    let ok = stdio("ok");
    let (sampler, probe) = scripted_handle(vec![completed_text("kept")]);
    let mut spawned = spawn_with(servers([failing, ok]), sampler, probe).await;
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;
    wait_until(|| {
        spawned
            .handle
            .mcp_snapshot()
            .is_some_and(|snap| snap.statuses.get("docs") == Some(&McpServerStatus::Ready))
    })
    .await;
    wait_until(|| spawned.handle.extension_snapshot().dirty).await;
    let before = spawned.handle.mcp_snapshot().unwrap();
    assert!(before
        .registrations
        .iter()
        .any(|tool| tool.tool.id() == "docs__echo"));
    assert!(before
        .registrations
        .iter()
        .any(|tool| tool.tool.id() == "ok__echo"));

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
    assert_eq!(
        timeout(Duration::from_secs(8), rx).await.unwrap().unwrap(),
        TurnOutcome::Completed {
            final_text: "kept".into()
        }
    );
    let after = spawned.handle.mcp_snapshot().unwrap();
    assert!(after.generation > before.generation);
    assert_eq!(after.statuses.get("docs"), Some(&McpServerStatus::Failed));
    assert_eq!(after.statuses.get("ok"), Some(&McpServerStatus::Ready));
    assert!(!after
        .registrations
        .iter()
        .any(|tool| tool.tool.id().starts_with("docs__")));
    assert!(after
        .registrations
        .iter()
        .any(|tool| tool.tool.id() == "ok__echo"));
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn completed_refresh_applies_when_turn_cancels_at_the_same_moment() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::mem::forget(dir);
    let runtime = Arc::new(mcp::McpRuntime::new(servers([stdio("docs")]), cwd));
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let ops = ExtensionOps::from_runtime(Arc::clone(&runtime));
    let bridge = ToolBridge::new();
    ops.apply_mcp_tools(&bridge);
    let applied_before = bridge.snapshot().generation;
    assert!(applied_before > 0, "initialize must publish a catalog");
    assert!(bridge.contains("docs__echo"));

    runtime.mark_dirty("docs");
    runtime.refresh_dirty().await.expect("refresh_dirty");
    assert!(
        !runtime.is_dirty(),
        "refresh_dirty commits by clearing dirty"
    );
    let committed = runtime.snapshot().generation;
    assert!(
        committed > applied_before,
        "refresh_dirty must bump generation before returning"
    );

    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = ops.run_refresh(&cancel, &bridge).await;
    assert_eq!(result, Err("cancelled".into()));

    assert!(
        bridge.snapshot().generation == committed || runtime.is_dirty(),
        "refresh that finished as the turn cancelled must apply generation {committed} (bridge {}) or stay dirty",
        bridge.snapshot().generation
    );
    assert!(
        bridge.contains("docs__echo") || runtime.is_dirty(),
        "applied catalog must keep server tools"
    );
    let _ = runtime.shutdown().await;
}

#[tokio::test]
async fn cancelled_reconnect_does_not_replace_at_same_generation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::mem::forget(dir);
    let mut delayed = stdio("docs");
    delayed.env.insert("LIST_DELAY_MS".into(), "800".into());
    let runtime = Arc::new(mcp::McpRuntime::new(servers([delayed]), cwd));
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let ops = ExtensionOps::from_runtime(Arc::clone(&runtime));
    let bridge = ToolBridge::new();
    ops.apply_mcp_tools(&bridge);
    let applied = bridge.snapshot().generation;
    assert!(applied > 0);
    assert!(bridge.contains("docs__echo"));
    let attempts_before = ops.mcp_replace_generations();
    assert_eq!(attempts_before, vec![applied]);

    let cancel = CancellationToken::new();
    let worker = {
        let ops = ops.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            ops.run_reconnect_or_reload(ExtensionOperationKind::Reconnect, &cancel, None)
                .await
        })
    };
    wait_until(|| {
        let snap = runtime.snapshot();
        snap.generation == applied
            && snap.statuses.get("docs") == Some(&McpServerStatus::Connecting)
            && snap.registrations.is_empty()
    })
    .await;

    // Actor still calls apply_mcp_tools on cancelled Reconnect/Reload.
    ops.apply_mcp_tools(&bridge);
    assert_eq!(
        ops.mcp_replace_generations(),
        attempts_before,
        "cancelled reconnect must not call replace_mcp_tools with a non-increasing generation ({applied}); CAS swallowing StaleGeneration would hide a wipe of {:?}",
        runtime.snapshot().registrations
    );
    assert_eq!(bridge.snapshot().generation, applied);
    assert!(
        bridge.contains("docs__echo"),
        "same-generation replace must not drop tools"
    );

    cancel.cancel();
    worker.abort();
    let _ = worker.await;

    let reload_cancel = CancellationToken::new();
    reload_cancel.cancel();
    let reload = ops
        .run_reconnect_or_reload(ExtensionOperationKind::Reload, &reload_cancel, None)
        .await;
    assert_eq!(reload, Err("cancelled".into()));
    ops.apply_mcp_tools(&bridge);
    assert_eq!(
        ops.mcp_replace_generations(),
        attempts_before,
        "cancelled reload must not call replace_mcp_tools at generation {applied}"
    );
    assert!(bridge.contains("docs__echo"));
    let _ = runtime.shutdown().await;
}

#[tokio::test]
async fn cancel_interrupts_reconnect_handshake_before_startup_timeout() {
    let mut hang = stdio("docs");
    hang.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    hang.startup_timeout_sec = 8;
    let runtime = Arc::new(mcp::McpRuntime::with_startup_limits(
        servers([hang]),
        std::env::temp_dir(),
        4,
        Duration::from_secs(1),
    ));
    let _ = runtime.initialize(CancellationToken::new()).await;
    assert_eq!(
        runtime.snapshot().statuses.get("docs"),
        Some(&McpServerStatus::Failed)
    );
    let ops = ExtensionOps::from_runtime(Arc::clone(&runtime));
    let cancel = CancellationToken::new();
    let worker = {
        let ops = ops.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            ops.run_reconnect_or_reload(ExtensionOperationKind::Reconnect, &cancel, Some("docs"))
                .await
        })
    };
    wait_until(|| runtime.snapshot().statuses.get("docs") == Some(&McpServerStatus::Connecting))
        .await;
    cancel.cancel();
    let result = timeout(Duration::from_secs(2), worker)
        .await
        .expect("cancelled reconnect must not wait for startup timeout")
        .expect("join");
    assert_eq!(result, Err("cancelled".into()));
    assert_ne!(
        runtime.snapshot().statuses.get("docs"),
        Some(&McpServerStatus::Connecting)
    );
    let _ = runtime.shutdown().await;
}

#[tokio::test]
async fn prompt_during_reconnect_waits_for_extensions() {
    let mut delayed = stdio("docs");
    delayed.env.insert("LIST_DELAY_MS".into(), "800".into());
    delayed.startup_timeout_sec = 10;
    let (sampler, probe) = scripted_handle(vec![completed_text("after-reconnect")]);
    let mut spawned = spawn_with(servers([delayed]), sampler, probe).await;
    wait_until(|| {
        spawned
            .handle
            .mcp_status()
            .iter()
            .any(|server| server.name == "docs" && server.status == McpServerStatus::Ready)
    })
    .await;
    assert_eq!(spawned.probe.submits.load(Ordering::SeqCst), 0);

    let submitted = spawned.handle.submit_mcp_reconnect("docs".into());
    wait_until(|| {
        spawned
            .handle
            .mcp_status()
            .iter()
            .any(|server| server.name == "docs" && server.status == McpServerStatus::Connecting)
    })
    .await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "during-reconnect".into(),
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
    assert_eq!(
        spawned.probe.submits.load(Ordering::SeqCst),
        0,
        "prompt must not sample against the closed reconnect snapshot"
    );
    timeout(Duration::from_secs(8), submitted.completion)
        .await
        .expect("reconnect completion timed out")
        .expect("reconnect completion dropped")
        .expect("reconnect");
    assert_eq!(
        timeout(Duration::from_secs(8), rx).await.unwrap().unwrap(),
        TurnOutcome::Completed {
            final_text: "after-reconnect".into()
        }
    );
    assert!(spawned.probe.submits.load(Ordering::SeqCst) >= 1);
    spawned.handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn reload_continues_after_one_server_fails() {
    let mut bad = stdio("bad");
    bad.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    bad.startup_timeout_sec = 1;
    let runtime = Arc::new(mcp::McpRuntime::new(
        servers([stdio("ok"), bad]),
        std::env::temp_dir(),
    ));
    let _ = runtime.initialize(CancellationToken::new()).await;
    let pids_before = runtime.child_pids();
    assert_eq!(
        pids_before.len(),
        1,
        "only the healthy server should be live"
    );
    let ops = ExtensionOps::from_runtime(Arc::clone(&runtime));
    let result = ops
        .run_reconnect_or_reload(
            ExtensionOperationKind::Reload,
            &CancellationToken::new(),
            None,
        )
        .await;
    assert!(result.is_err(), "{result:?}");
    let snap = runtime.snapshot();
    assert_eq!(
        snap.statuses.get("ok"),
        Some(&McpServerStatus::Ready),
        "healthy server must reconnect even if a sibling fails: {snap:?}"
    );
    let pids_after = runtime.child_pids();
    assert_eq!(pids_after.len(), 1);
    assert_ne!(
        pids_before, pids_after,
        "ok must still be reconnected after a sibling failure"
    );
    let _ = runtime.shutdown().await;
}

#[tokio::test]
async fn no_mcp_config_does_not_start_initialize() {
    let (sampler, probe) = scripted_handle(vec![completed_text("plain")]);
    let spawned = spawn_with(BTreeMap::new(), sampler, probe).await;
    assert!(spawned.handle.mcp_snapshot().is_none());
    assert_eq!(spawned.handle.extension_snapshot().in_flight, None);
    assert_eq!(
        spawned.handle.extension_snapshot().status,
        ExtensionServerStatus::Disabled
    );
    let _ = SESSION_STARTUP_DEADLINE_SECS;
    spawned.handle.send(SessionCommand::Shutdown);
}

#[allow(dead_code)]
fn _path_type(_cwd: PathBuf) {}
