use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{
    scripted_handle, SamplerHandle, SamplingEvent, ScriptedProbe, ScriptedResponse,
};
use nanobuild_shell::{
    AgentHost, ExtensionOperationKind, ExtensionOps, ExtensionServerStatus, SessionCommand,
    SessionEvent, SessionHandle, SessionWiring, TurnOutcome, TurnPreparation,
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

struct Spawned {
    handle: SessionHandle,
    ops: ExtensionOps,
    probe: ScriptedProbe,
    events: nanobuild_shell::SessionEventReceiver,
}

async fn spawn_with_ops(
    ops: ExtensionOps,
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
        test_wiring().with_extension_ops(ops.clone()),
    );
    let events = handle.subscribe().unwrap();
    Spawned {
        handle,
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
    let deadline = Instant::now() + Duration::from_secs(2);
    while !pred() {
        if Instant::now() >= deadline {
            panic!("timed out waiting for fixture condition");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn recv_until(
    events: &mut nanobuild_shell::SessionEventReceiver,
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
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: tx });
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
            .any(|item| matches!(item, nanobuild_types::ConversationItem::User(_))),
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
        prompt_id: "p1".into(),
        text: "hi".into(),
        respond_to: tx,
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
    let _ = rx;
}

#[tokio::test]
async fn cancel_during_turn_preparation_does_not_sample() {
    let mut spawned = spawn_hanging().await;
    let (tx, rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        prompt_id: "prep-cancel".into(),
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

    let (ack_tx, ack_rx) = oneshot::channel();
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ack_tx });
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
        prompt_id: "dirty-1".into(),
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
    assert!(spawned.ops.refresh_started() >= 1);

    assert_eq!(
        timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
        TurnOutcome::Completed {
            final_text: "after-refresh".into()
        }
    );
    assert!(spawned.probe.submits.load(Ordering::SeqCst) >= 1);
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

#[allow(dead_code)]
fn _submitted_skill_type_exists(skill: nanobuild_shell::SubmittedSkill) {
    let _ = (skill.prompt_id, skill.completion);
}
