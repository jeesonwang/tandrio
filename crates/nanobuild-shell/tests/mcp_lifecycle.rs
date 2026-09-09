use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_mcp::{
    fixture_server_bin, McpServerConfig, McpServerStatus, SESSION_STARTUP_DEADLINE_SECS,
};
use nanobuild_sampler::{
    scripted_handle, SamplerHandle, SamplingEvent, ScriptedProbe, ScriptedResponse,
};
use nanobuild_shell::{
    AgentHost, ExtensionOperationKind, ExtensionServerStatus, SessionCommand, SessionEvent,
    SessionHandle, SessionWiring, TurnOutcome, TurnPreparation,
};
use nanobuild_tools::AtomicPermission;
use nanobuild_types::{ApiBackend, ConversationResponse, ProviderScope};
use tokio::sync::oneshot;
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
    events: nanobuild_shell::SessionEventReceiver,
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
    events: &mut nanobuild_shell::SessionEventReceiver,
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
        prompt_id: "p1".into(),
        text: "hi".into(),
        respond_to: tx,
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
    let _ = rx;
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
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: tx });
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
        prompt_id: "after-cancel".into(),
        text: "hi".into(),
        respond_to: tx,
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
        prompt_id: "prep".into(),
        text: "hi".into(),
        respond_to: tx,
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
        prompt_id: "queued".into(),
        text: "queued".into(),
        respond_to: queued_tx,
    });
    let (ack_tx, ack_rx) = oneshot::channel();
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ack_tx });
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
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ack_tx });
    timeout(Duration::from_secs(3), ack_rx)
        .await
        .expect("initialize cancel ack")
        .expect("ack dropped");
    wait_until(|| spawned.handle.extension_snapshot().in_flight.is_none()).await;

    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        prompt_id: "resume".into(),
        text: "hi".into(),
        respond_to: tx,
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
        prompt_id: "refresh".into(),
        text: "hi".into(),
        respond_to: tx,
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
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ack_tx });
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
        prompt_id: "resume".into(),
        text: "hi".into(),
        respond_to: tx,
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
        prompt_id: "dirty".into(),
        text: "hi".into(),
        respond_to: tx,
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
        prompt_id: "refresh-fail".into(),
        text: "hi".into(),
        respond_to: tx,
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
