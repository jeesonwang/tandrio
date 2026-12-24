//! Task 4: follow-up modes (steer/queue/note), wait_agent, interrupt_agent,
//! concurrent reload/eviction races, and AgentMessage compaction retention.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chat::usage::{meta_path_for, read_meta};
use protocol::{
    AgentMessageDraft, AgentMessageItem, AgentMessageKind, AgentTurnStatus, ConversationItem,
    ConversationResponse, RouteItem, SessionMetaItem, TokenUsage, UsageCompleteness,
};
use sampler::{SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, AgentTreeManager, ChildConfigResolver, ChildSessionConfig, InjectTestPause,
    PersistedChildConfig, ReloadConfigError, SessionCommand, SessionWiring, SpawnPause,
    SpawnTestGate, SubagentBoot, SubagentError, SubagentStore, WaitTestHooks,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    AgentMessageMode, AgentSnapshot, AgentStatus, AgentWaitResult, ForkTurns, Tool, ToolContext,
    WaitAgentTool, WaitBounds, MAX_DISPLAY_BYTES,
};

use super::{
    completed, has_subagent_taint, scripted_session, summary_event, wait_until, ParentFixture,
};

const QUEUE_PREFIX: &str = "The parent agent queued a follow-up task:";
const STEER_PREFIX: &str = "The parent agent sent a follow-up while you were working:";
const CANCELLED_BODY: &str = "The turn was cancelled.";

struct KeepTemplateResolver(ChildSessionConfig);

#[async_trait]
impl ChildConfigResolver for KeepTemplateResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        let mut rebuilt = self.0.clone();
        rebuilt.reload_spec = saved.clone();
        Ok(rebuilt)
    }
}

async fn manager_with_template(fixture: &ParentFixture) -> AgentTreeManager {
    let template = fixture.handle.snapshot_for_subagent().await.unwrap();
    let resolver: Arc<dyn ChildConfigResolver> = Arc::new(KeepTemplateResolver(template));
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
    fixture.manager_with_boot(SubagentBoot::empty(store), resolver)
}

fn gated(started: Arc<Notify>, release: Arc<Notify>, text: &str) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started,
        release,
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, Vec::new()),
        }],
    }
}

fn completed_with_usage(text: &str, total: u64) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(text, Vec::new());
    response.usage = Some(TokenUsage {
        total_tokens: Some(total),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    });
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

fn child_text(fixture: &ParentFixture) -> String {
    let path = fixture.observed.lock().expect("observed")[0]
        .session_path
        .clone();
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let mut parts = Vec::new();
    for line in raw.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(content) = value.get("content").and_then(|item| item.as_str()) {
            parts.push(content.to_string());
        }
        if let Some(body) = value.get("body").and_then(|item| item.as_str()) {
            parts.push(body.to_string());
        }
    }
    parts.join("\n")
}

fn parent_messages(items: &[ConversationItem]) -> Vec<AgentMessageItem> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(msg) => Some(msg.clone()),
            _ => None,
        })
        .collect()
}

async fn lookup_by_path(manager: &AgentTreeManager, path: &str) -> AgentSnapshot {
    manager
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|s| s.canonical_path == path)
        .unwrap_or_else(|| panic!("missing {path}"))
}

async fn wait_status(manager: &AgentTreeManager, path: &str, status: AgentStatus) -> AgentSnapshot {
    let manager = manager.clone();
    let watched = path.to_string();
    timeout(Duration::from_secs(5), async move {
        loop {
            if let Ok(snaps) = manager.snapshots().await {
                if let Some(snap) = snaps.into_iter().find(|s| s.canonical_path == watched) {
                    if snap.status == status {
                        return snap;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {path} to reach {status:?}"))
}

async fn wait_for_activity(manager: &AgentTreeManager) -> tools::AgentWaitResult {
    let manager = manager.clone();
    let root_id = manager.root_session_id().to_string();
    timeout(
        Duration::from_secs(5),
        manager.wait_agent(&root_id, Some(4_000), &CancellationToken::new()),
    )
    .await
    .expect("wait timeout")
    .expect("wait")
}

fn msg_draft(
    sender_session_id: &str,
    sender_path: &str,
    message_id: &str,
    turn_id: Option<&str>,
    body: &str,
) -> AgentMessageDraft {
    AgentMessageDraft {
        message_id: message_id.into(),
        sender_session_id: sender_session_id.into(),
        sender_path: sender_path.into(),
        recipient_session_id: "root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::TurnResult,
        turn_id: turn_id.map(str::to_string),
        status: Some(AgentTurnStatus::Completed),
        body: body.into(),
        background_tasks: None,
        truncated: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_and_wait() {
    let running_started = Arc::new(Notify::new());
    let running_release = Arc::new(Notify::new());
    let queued_started = Arc::new(Notify::new());
    let queued_release = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        2,
        vec![
            completed_with_usage("first-answer", 424_242),
            gated(
                Arc::clone(&running_started),
                Arc::clone(&running_release),
                "running-visible",
            ),
            completed("after-steer-answer"),
            gated(
                Arc::clone(&queued_started),
                Arc::clone(&queued_release),
                "queued-answer",
            ),
            completed("idle-queue-answer"),
            completed("idle-steer-answer"),
        ],
    )
    .await;
    fixture.open_idle_checkpoint();
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    let spawned = manager
        .spawn_agent(
            &root_id,
            "initial",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    assert_eq!(spawned.task_name, "/root/initial");
    let done = wait_status(&manager, "/root/initial", AgentStatus::Completed).await;
    let turn_1 = done.last_turn_id.clone().expect("turn-1");
    assert!(done.resident && done.resumable);
    let first_msg = timeout(Duration::from_secs(5), async {
        loop {
            let msgs = parent_messages(&fixture.handle.items().await.unwrap());
            if let Some(m) = msgs.into_iter().find(|m| m.sender_path == "/root/initial") {
                return m;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first TurnResult arrived");
    assert_eq!(first_msg.turn_id.as_deref(), Some(turn_1.as_str()));
    assert_eq!(first_msg.body, "first-answer");
    assert_eq!(first_msg.kind, AgentMessageKind::TurnResult);
    assert_eq!(first_msg.status, Some(AgentTurnStatus::Completed));
    let parent_meta = read_meta(&meta_path_for(&fixture.handle.session_path()))
        .expect("parent meta")
        .expect("parent usage");
    assert_ne!(parent_meta.usage.authoritative_total, Some(424_242));
    let child_meta = read_meta(&meta_path_for(
        &fixture.observed.lock().unwrap()[0].session_path,
    ))
    .expect("child meta")
    .expect("child usage");
    assert_eq!(child_meta.usage.authoritative_total, Some(424_242));

    let blank = manager
        .send_agent_message(
            &root_id,
            "/root/initial",
            AgentMessageMode::Steer,
            "   ".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("blank");
    assert!(matches!(blank, SubagentError::InvalidArguments(_)));
    let missing = manager
        .send_agent_message(
            &root_id,
            "/root/missing_agent",
            AgentMessageMode::Steer,
            "hello".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("missing");
    assert_eq!(missing, SubagentError::NotFound);

    // Note on idle child does NOT wake a turn, keeps status Completed, pushes message into inbox.
    let note_res = manager
        .send_agent_message(
            &root_id,
            "/root/initial",
            AgentMessageMode::Note,
            "quiet-note".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("idle note");
    assert!(note_res.accepted);
    assert_eq!(
        lookup_by_path(&manager, "/root/initial").await.status,
        AgentStatus::Completed
    );

    // Steer on idle child wakes a new turn and carries the note along.
    let steer_idle = manager
        .send_agent_message(
            &root_id,
            "/root/initial",
            AgentMessageMode::Steer,
            "wake-steer".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("idle steer");
    assert_ne!(steer_idle.message_id, turn_1);
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("running started");

    // Steer while running injects during current turn.
    manager
        .send_agent_message(
            &root_id,
            "/root/initial",
            AgentMessageMode::Steer,
            "mid-turn-steer".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("running steer");
    running_release.notify_one();
    wait_status(&manager, "/root/initial", AgentStatus::Completed).await;
    let after_steer = timeout(Duration::from_secs(3), async {
        loop {
            let msgs = parent_messages(&fixture.handle.items().await.unwrap());
            if msgs
                .iter()
                .any(|m| m.body == "after-steer-answer" || m.body == "running-visible")
            {
                return msgs;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("after steer TurnResult arrived");
    assert!(
        after_steer
            .iter()
            .any(|m| m.body == "after-steer-answer" || m.body == "running-visible"),
        "{after_steer:?}"
    );
    let _ = child_text(&fixture);
    let _ = QUEUE_PREFIX;
    let _ = STEER_PREFIX;
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_cancel_before_accept() {
    let fixture = ParentFixture::boot_with(
        2,
        vec![completed("resident-ok"), completed("accepted-turn-2")],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "resident",
            "resident".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/resident", AgentStatus::Completed).await;

    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    manager.set_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let call_id = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .send_agent_message(
                &task_root,
                "/root/resident",
                AgentMessageMode::Steer,
                "do-not-accept".into(),
                Some("turn-1"),
                &call_id,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .expect("held before submit");
    assert!(has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    assert!(!child_text(&fixture).contains("do-not-accept"));
    cancel.cancel();
    gate.release.notify_waiters();
    manager.set_test_gate(None);
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("cancel join")
        .unwrap();
    assert_eq!(error, Err(SubagentError::Cancelled));
    tokio::task::yield_now().await;
    assert!(!child_text(&fixture).contains("do-not-accept"));

    let persisted = fixture.finish_turn().await;
    assert!(has_subagent_taint(&persisted));

    // Phase 2: fresh checkpoint isolates an unaccepted follow-up (rolling back its provisional
    // mark cleanly), yet preserves taint on that checkpoint once another call was accepted.
    fixture.open_checkpoint().await;
    assert!(!has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    manager.set_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let fresh_call = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .send_agent_message(
                &task_root,
                "/root/resident",
                AgentMessageMode::Queue,
                "fresh-checkpoint".into(),
                Some("turn-2"),
                &fresh_call,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .expect("fresh hold");
    assert!(has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    cancel.cancel();
    gate.release.notify_waiters();
    manager.set_test_gate(None);
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("fresh cancel")
        .unwrap();
    assert_eq!(error, Err(SubagentError::Cancelled));
    assert!(!has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    assert!(!child_text(&fixture).contains("fresh-checkpoint"));

    // Once turn-2 accepts an actual follow-up, cancelling another follow-up before accept must
    // preserve turn-2's taint.
    manager
        .send_agent_message(
            &root_id,
            "/root/resident",
            AgentMessageMode::Queue,
            "accepted-in-turn-2".into(),
            Some("turn-2"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("accepted follow-up on turn-2");
    wait_status(&manager, "/root/resident", AgentStatus::Completed).await;
    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    manager.set_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let second_call = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .send_agent_message(
                &task_root,
                "/root/resident",
                AgentMessageMode::Queue,
                "cancelled-after-accepted".into(),
                Some("turn-2"),
                &second_call,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .expect("held after accepted effect");
    cancel.cancel();
    gate.release.notify_waiters();
    manager.set_test_gate(None);
    assert_eq!(
        timeout(Duration::from_secs(3), task)
            .await
            .expect("second cancel")
            .unwrap(),
        Err(SubagentError::Cancelled)
    );
    assert!(
        has_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default()),
        "accepted effect on this checkpoint preserves taint after an unaccepted follow-up cancels"
    );
    assert!(!child_text(&fixture).contains("cancelled-after-accepted"));
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_generation_rollback_lets_spawn_commit() {
    let fixture = ParentFixture::boot_with_scripts(
        2,
        vec![vec![completed("first-ok")], vec![completed("second-ok")]],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "first",
            "first".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("first");
    wait_status(&manager, "/root/first", AgentStatus::Completed).await;
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;

    let pause = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    manager.set_test_gate(Some(pause.clone()));
    let manager_b = manager.clone();
    let root_b = root_id.clone();
    let call_b = fixture.next_call_id();
    let task_b = tokio::spawn(async move {
        manager_b
            .spawn_agent(
                &root_b,
                "second",
                "second".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("turn-2"),
                &call_b,
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("spawn b parked");

    let follow_pause = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    manager.set_test_gate(Some(follow_pause.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let call_follow = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .send_agent_message(
                &task_root,
                "/root/first",
                AgentMessageMode::Steer,
                "bumps-generation".into(),
                Some("turn-2"),
                &call_follow,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), follow_pause.entered.notified())
        .await
        .expect("follow-up held before submit");
    cancel.cancel();
    follow_pause.release.notify_waiters();
    manager.set_test_gate(None);
    assert_eq!(
        timeout(Duration::from_secs(3), task)
            .await
            .expect("follow-up join")
            .unwrap(),
        Err(SubagentError::Cancelled)
    );
    let first_snap = lookup_by_path(&manager, "/root/first").await;
    assert_eq!(first_snap.status, AgentStatus::Completed);
    assert_eq!(first_snap.task_line.as_deref(), Some("first"));
    let first_transcript =
        std::fs::read_to_string(first_snap.session_path.clone().expect("first transcript"))
            .unwrap_or_default();
    assert!(!first_transcript.contains("bumps-generation"));

    pause.release.notify_waiters();
    let second = timeout(Duration::from_secs(3), task_b)
        .await
        .expect("spawn b")
        .expect("join")
        .expect("rolled-back follow-up must let spawn b commit");
    assert_eq!(second.task_name, "/root/second");
    wait_status(&manager, "/root/second", AgentStatus::Completed).await;
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_cancel_after_accept_keeps_running() {
    let fixture = ParentFixture::boot_with_turns(1).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "resident",
            "resident".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/resident", AgentStatus::Completed).await;
    let observe = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    manager.set_test_gate(Some(observe.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let call_id = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .send_agent_message(
                &task_root,
                "/root/resident",
                AgentMessageMode::Steer,
                "accepted-text".into(),
                Some("turn-1"),
                &call_id,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), observe.entered.notified())
        .await
        .expect("before observe");
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel.cancel();
    observe.release.notify_waiters();
    manager.set_test_gate(None);
    assert_eq!(
        timeout(Duration::from_secs(3), task)
            .await
            .expect("join")
            .unwrap(),
        Err(SubagentError::Cancelled)
    );
    wait_until(|| child_text(&fixture).contains("accepted-text")).await;
    assert!(has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_interrupt_drops_pending_work_and_resumes_only_on_new_input() {
    let running_started = Arc::new(Notify::new());
    let running_release = Arc::new(Notify::new());
    let queued_started = Arc::new(Notify::new());
    let queued_release = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        1,
        vec![
            gated(
                Arc::clone(&running_started),
                running_release,
                "should-cancel",
            ),
            gated(
                Arc::clone(&queued_started),
                queued_release,
                "queued-continues",
            ),
        ],
    )
    .await;
    fixture.open_idle_checkpoint();
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "interrupt_me",
            "interrupt-me".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("child running");
    let cancel = CancellationToken::new();
    let target = "/root/interrupt_me";
    let child = manager.resolve_target(&root_id, target).unwrap();
    let mut ids = Vec::new();
    for (mode, body) in [
        (AgentMessageMode::Queue, "discard-queue-a"),
        (AgentMessageMode::Note, "keep-note"),
        (AgentMessageMode::Queue, "discard-queue-b"),
        (AgentMessageMode::Steer, "discard-steer"),
    ] {
        let sent = manager
            .send_agent_message(
                &root_id,
                target,
                mode,
                body.into(),
                Some("turn-1"),
                &fixture.next_call_id(),
                &cancel,
            )
            .await
            .unwrap();
        if mode != AgentMessageMode::Note {
            ids.push(sent.message_id);
        }
    }
    let interrupted = manager
        .interrupt_agent(
            &root_id,
            "/root/interrupt_me",
            Some("turn-1"),
            "int-1",
            &CancellationToken::new(),
        )
        .await
        .expect("interrupt");
    assert_eq!(interrupted.previous_status, AgentStatus::Running);
    let snap = lookup_by_path(&manager, target).await;
    assert_eq!(snap.status, AgentStatus::Interrupted);
    assert!(snap.resident && snap.resumable);
    assert_eq!(interrupted.dropped_followups, 3);
    assert_eq!(manager.pending_inbox_len(&child), 1);
    assert!(!manager.has_open_agents());
    let again = manager
        .interrupt_agent(&root_id, target, Some("turn-1"), "int-1", &cancel)
        .await
        .unwrap();
    assert_eq!(again, interrupted);
    let msgs = timeout(Duration::from_secs(3), async {
        loop {
            let msgs = parent_messages(&fixture.handle.items().await.unwrap());
            if msgs.len() >= 4 {
                return msgs;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("T1 and each dropped follow-up must have separate results");
    assert_eq!(msgs.len(), 4);
    assert!(msgs.iter().all(|m| m.kind == AgentMessageKind::TurnResult
        && m.status == Some(AgentTurnStatus::Interrupted)));
    assert!(msgs
        .iter()
        .any(|m| m.body == CANCELLED_BODY && m.turn_id == snap.last_turn_id));
    let wait = wait_for_activity(&manager).await;
    assert!(!wait.timed_out);
    for id in ids {
        assert_eq!(
            msgs.iter()
                .filter(|m| m.body.contains(&id)
                    && m.body.contains("cancelled")
                    && m.turn_id.is_none())
                .count(),
            1
        );
        assert_eq!(wait.message.matches(&id).count(), 1);
    }
    assert!(
        timeout(Duration::from_millis(100), queued_started.notified())
            .await
            .is_err()
    );
    manager
        .send_agent_message(
            &root_id,
            target,
            AgentMessageMode::Steer,
            "new-direction".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &cancel,
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(3), queued_started.notified())
        .await
        .unwrap();
    let text = child_text(&fixture);
    assert!(
        text.contains("interrupt-me")
            && text.contains("keep-note")
            && text.contains("new-direction"),
        "{text}"
    );
    assert!(!text.contains("discard-"), "{text}");
    assert_eq!(lookup_by_path(&manager, target).await.session_id, child);
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_interrupt_idle_interrupted_is_idempotent() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fixture =
        ParentFixture::boot_with(1, vec![gated(started.clone(), release, "cancel-me")]).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "alone",
            "alone".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("running");
    let first = manager
        .interrupt_agent(
            &root_id,
            "/root/alone",
            Some("turn-1"),
            "int-first",
            &CancellationToken::new(),
        )
        .await
        .expect("interrupt");
    assert_eq!(first.previous_status, AgentStatus::Running);
    let snap = wait_status(&manager, "/root/alone", AgentStatus::Interrupted).await;
    assert!(snap.resident && snap.resumable);
    let second = timeout(
        Duration::from_secs(1),
        manager.interrupt_agent(
            &root_id,
            "/root/alone",
            Some("turn-1"),
            "int-second",
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("second interrupt")
    .expect("idempotent");
    assert_eq!(second.previous_status, AgentStatus::Interrupted);
    assert_eq!(second.dropped_followups, 0);
    let resumed = manager
        .send_agent_message(
            &root_id,
            "/root/alone",
            AgentMessageMode::Steer,
            "after-cancel".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("resume");
    assert!(resumed.accepted);
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_reports_summary_without_bodies() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "waiter",
            "waiter".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/waiter", AgentStatus::Completed).await;
    let backlog = wait_for_activity(&manager).await;
    assert!(!backlog.timed_out);
    assert!(backlog.message.contains("/root/waiter"), "{backlog:?}");
    let encoded = serde_json::to_string(&backlog).unwrap();
    assert!(!encoded.contains("child-ok"), "{encoded}");

    let waiter_sid = manager.resolve_target(&root_id, "/root/waiter").unwrap();
    for _ in 0..550 {
        manager
            .send_agent_message(
                &waiter_sid,
                "/root",
                AgentMessageMode::Note,
                "body-should-not-leak".into(),
                None,
                &fixture.next_call_id(),
                &CancellationToken::new(),
            )
            .await
            .expect("push high backlog note");
    }
    let tool = WaitAgentTool::new(
        manager.root_control(),
        WaitBounds {
            min_ms: 1,
            default_ms: 1_000,
            max_ms: 60_000,
        },
    );
    let mut ctx = ToolContext::new(fixture.handle.session_path(), CancellationToken::new());
    ctx.call_id = Some("wait-backlog".into());
    let args = serde_json::from_value(serde_json::json!({ "timeout_ms": 1 })).unwrap();
    let run = tool.run(&ctx, args).await;
    assert!(run.ok, "{}", run.prompt_text);
    assert!(
        run.prompt_text.len() <= MAX_DISPLAY_BYTES,
        "wait JSON exceeded 16 KiB cap: {}",
        run.prompt_text.len()
    );
    let parsed: AgentWaitResult =
        serde_json::from_str(&run.prompt_text).expect("valid bounded wait JSON");
    assert!(!parsed.timed_out);
    assert!(parsed.message.ends_with("..."), "{parsed:?}");
    assert!(
        !run.prompt_text.contains("body-should-not-leak"),
        "{}",
        run.prompt_text
    );

    let drained = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .expect("post-drain wait");
    assert!(
        drained.timed_out,
        "high backlog must be consumed: {drained:?}"
    );

    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_consumes_existing_activity() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "consumer",
            "consumer".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/consumer", AgentStatus::Completed).await;
    let first = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .unwrap();
    assert!(!first.timed_out);
    let second = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .unwrap();
    assert!(second.timed_out);

    let after = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    manager.set_wait_hooks(WaitTestHooks {
        after_subscribe_before_recheck: Some(after.clone()),
        timeout_fire: Some(Arc::new(Notify::new())),
        ..WaitTestHooks::default()
    });
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .wait_agent(&task_root, Some(10_000), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), after.entered.notified())
        .await
        .expect("subscribed");
    let consumer_sid = manager.resolve_target(&root_id, "/root/consumer").unwrap();
    manager
        .send_agent_message(
            &consumer_sid,
            "/root",
            AgentMessageMode::Note,
            "hidden note".into(),
            None,
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    after.release.notify_waiters();
    let caught = timeout(Duration::from_secs(3), task)
        .await
        .expect("join")
        .unwrap()
        .unwrap();
    assert!(!caught.timed_out, "{caught:?}");

    let on_timeout = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    let timeout_fire = Arc::new(Notify::new());
    let parked_timeout = Arc::new(Notify::new());
    manager.set_wait_hooks(WaitTestHooks {
        timeout_fire: Some(Arc::clone(&timeout_fire)),
        parked: Some(Arc::clone(&parked_timeout)),
        on_timeout_before_recheck: Some(on_timeout.clone()),
        ..WaitTestHooks::default()
    });
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .wait_agent(&task_root, Some(10_000), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), parked_timeout.notified())
        .await
        .expect("parked before timeout fire");
    timeout_fire.notify_one();
    timeout(Duration::from_secs(3), on_timeout.entered.notified())
        .await
        .expect("timeout gate");
    manager
        .send_agent_message(
            &consumer_sid,
            "/root",
            AgentMessageMode::Note,
            "beats-timeout".into(),
            None,
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    on_timeout.release.notify_waiters();
    let beat = timeout(Duration::from_secs(3), task)
        .await
        .expect("join")
        .unwrap()
        .unwrap();
    assert!(!beat.timed_out, "{beat:?}");
    assert!(beat.message.contains("/root/consumer"), "{beat:?}");

    let parked = Arc::new(Notify::new());
    manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        timeout_fire: Some(Arc::new(Notify::new())),
        ..WaitTestHooks::default()
    });
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let waiting = tokio::spawn(async move {
        task_manager
            .wait_agent(&task_root, Some(10_000), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), parked.notified())
        .await
        .expect("parked");
    let (tx, rx) = oneshot::channel();
    fixture.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "parent-interrupt".into(),
        text: "still injectable".into(),
        image_spans: Vec::new(),
        route: shell::FollowUpRoute::Queue,
        respond_to: tx,
    });
    let interrupted = timeout(Duration::from_secs(3), waiting)
        .await
        .expect("interrupted wait")
        .unwrap()
        .unwrap();
    assert!(!interrupted.timed_out, "{interrupted:?}");
    assert!(interrupted.message.contains("new input"), "{interrupted:?}");
    fixture.release_turn.notify_waiters();
    timeout(Duration::from_secs(3), fixture.turn_started.notified())
        .await
        .expect("queued parent turn");
    fixture.release_turn.notify_waiters();
    let outcome = timeout(Duration::from_secs(3), rx)
        .await
        .expect("parent prompt")
        .unwrap();
    assert!(
        matches!(outcome, shell::TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );

    manager.set_wait_hooks(WaitTestHooks::default());
    let immediate = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .unwrap();
    assert!(immediate.timed_out);

    let before = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    manager.set_wait_hooks(WaitTestHooks {
        before_claim: Some(before.clone()),
        timeout_fire: Some(Arc::new(Notify::new())),
        ..WaitTestHooks::default()
    });
    manager
        .send_agent_message(
            &consumer_sid,
            "/root",
            AgentMessageMode::Note,
            "unclaimed".into(),
            None,
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .wait_agent(&task_root, Some(10_000), &task_cancel)
            .await
    });
    timeout(Duration::from_secs(3), before.entered.notified())
        .await
        .expect("before claim");
    cancel.cancel();
    before.release.notify_waiters();
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("join")
        .unwrap();
    assert_eq!(error, Err(SubagentError::Cancelled));
    manager.set_wait_hooks(WaitTestHooks::default());
    let still = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .unwrap();
    assert!(!still.timed_out, "{still:?}");
    assert!(still.message.contains("/root/consumer"), "{still:?}");

    let _ = manager.shutdown_descendants().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_wakes_when_activity_arrives_after_recheck() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    let _release_parent = NotifyOnDrop(Arc::clone(&fixture.release_turn));
    manager
        .spawn_agent(
            &root_id,
            "recheck_gap",
            "recheck-gap".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/recheck_gap", AgentStatus::Completed).await;
    let drained = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .unwrap();
    assert!(!drained.timed_out);
    let gap = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    let _release_gap = NotifyOnDrop(Arc::clone(&gap.release));
    manager.set_wait_hooks(WaitTestHooks {
        after_recheck_before_park: Some(gap.clone()),
        ..WaitTestHooks::default()
    });
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let waiting = tokio::spawn(async move {
        task_manager
            .wait_agent(&task_root, Some(1_500), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), gap.entered.notified())
        .await
        .expect("recheck gap");
    let child_sid = manager
        .resolve_target(&root_id, "/root/recheck_gap")
        .unwrap();
    manager
        .send_agent_message(
            &child_sid,
            "/root",
            AgentMessageMode::Note,
            "in recheck gap".into(),
            None,
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("note in recheck gap");
    gap.release.notify_waiters();
    let started = std::time::Instant::now();
    let caught = timeout(Duration::from_secs(2), waiting)
        .await
        .expect("join")
        .expect("task")
        .expect("wait");
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "wait blocked until the deadline: {caught:?}"
    );
    assert!(!caught.timed_out, "{caught:?}");
    assert!(caught.message.contains("/root/recheck_gap"), "{caught:?}");
    manager.set_wait_hooks(WaitTestHooks::default());
    let _ = manager.shutdown_descendants().await;
}

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_concurrent_consumption() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "shared",
            "shared".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/shared", AgentStatus::Completed).await;
    let left_m = manager.clone();
    let right_m = manager.clone();
    let r_left = root_id.clone();
    let r_right = root_id.clone();
    let (left, right) = tokio::join!(
        async move {
            left_m
                .wait_agent(&r_left, Some(1), &CancellationToken::new())
                .await
        },
        async move {
            right_m
                .wait_agent(&r_right, Some(1), &CancellationToken::new())
                .await
        },
    );
    let left = left.unwrap();
    let right = right.unwrap();
    let won = usize::from(!left.timed_out) + usize::from(!right.timed_out);
    assert_eq!(won, 1, "left={left:?}, right={right:?}");
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_agent_message_persists_without_parent_turn() {
    let long = format!("{}你", "a".repeat(8191));
    assert!(long.len() > 8192);
    let fixture = ParentFixture::boot_with(1, vec![completed(&long)]).await;
    fixture.open_idle_checkpoint();
    let users_before = fixture
        .handle
        .items()
        .await
        .unwrap()
        .iter()
        .filter(|item| matches!(item, ConversationItem::User(_)))
        .count();
    let assistants_before = fixture
        .handle
        .items()
        .await
        .unwrap()
        .iter()
        .filter(|item| matches!(item, ConversationItem::Assistant(_)))
        .count();
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "long_child",
            "long-child".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let done = wait_status(&manager, "/root/long_child", AgentStatus::Completed).await;
    let msg = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(m) = parent_messages(&fixture.handle.items().await.unwrap())
                .into_iter()
                .find(|m| m.sender_path == "/root/long_child")
            {
                return m;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("long AgentMessage arrived");
    let items = fixture.handle.items().await.unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, ConversationItem::User(_)))
            .count(),
        users_before
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, ConversationItem::Assistant(_)))
            .count(),
        assistants_before
    );
    assert!(msg.truncated);
    assert!(msg.body.len() <= 8192);
    assert!(msg.body.is_char_boundary(msg.body.len()));
    assert!(!msg.body.contains('你'));
    assert!(child_text(&fixture).contains(&long));

    let dup_turn = done.last_turn_id.clone().expect("turn id");
    let again = fixture
        .handle
        .append_agent_message(msg_draft(
            &done.session_id,
            "/root/long_child",
            "dup-id",
            Some(&dup_turn),
            "duplicate",
        ))
        .await
        .unwrap();
    assert_eq!(again.notice_seq, msg.notice_seq);
    assert_eq!(
        parent_messages(&fixture.handle.items().await.unwrap()).len(),
        1
    );
    assert!(lookup_by_path(&manager, "/root/long_child").await.resident);
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_agent_message_preserves_queued_results() {
    let running_started = Arc::new(Notify::new());
    let running_release = Arc::new(Notify::new());
    let queued_started = Arc::new(Notify::new());
    let queued_release = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        1,
        vec![
            gated(
                running_started.clone(),
                Arc::clone(&running_release),
                "answer-a",
            ),
            gated(
                queued_started.clone(),
                Arc::clone(&queued_release),
                "answer-b",
            ),
        ],
    )
    .await;
    fixture.open_idle_checkpoint();
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "pair",
            "pair".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("a running");
    manager
        .send_agent_message(
            &root_id,
            "/root/pair",
            AgentMessageMode::Queue,
            "task-b".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("queue b");
    running_release.notify_waiters();
    timeout(Duration::from_secs(3), queued_started.notified())
        .await
        .expect("b running");
    let msgs = timeout(Duration::from_secs(3), async {
        loop {
            let m = parent_messages(&fixture.handle.items().await.unwrap());
            if m.iter().any(|msg| msg.body == "answer-a") {
                return m;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("answer-a arrived");
    let first_msg = msgs.iter().find(|m| m.body == "answer-a").unwrap();
    assert_eq!(first_msg.status, Some(AgentTurnStatus::Completed));
    let snap = lookup_by_path(&manager, "/root/pair").await;
    assert_eq!(snap.status, AgentStatus::Running);
    queued_release.notify_waiters();
    wait_status(&manager, "/root/pair", AgentStatus::Completed).await;
    let final_msgs = timeout(Duration::from_secs(3), async {
        loop {
            let m = parent_messages(&fixture.handle.items().await.unwrap());
            if m.iter().any(|msg| msg.body == "answer-a")
                && m.iter().any(|msg| msg.body == "answer-b")
            {
                return m;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("answer-b arrived");
    assert!(final_msgs.iter().any(|m| m.body == "answer-a"));
    assert!(final_msgs.iter().any(|m| m.body == "answer-b"));
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

async fn compact_session(
    dir: &std::path::Path,
    name: &str,
    scripts: Vec<ScriptedResponse>,
    window: u64,
) -> (shell::SessionHandle, sampler::ScriptedProbe) {
    let cwd = dir.to_path_buf();
    let chat = chat::ChatStateHandle::spawn(cwd.join(name), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = sampler::scripted_handle_with_limits(scripts, window, 1_024);
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ));
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::deny_by_default()),
        wiring,
    );
    (handle, probe)
}

async fn seed_compact_history(handle: &shell::SessionHandle) {
    handle
        .push_item(ConversationItem::user("early-user"))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::assistant("old-answer", Vec::new()))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::user("tail-user"))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::SessionMeta(SessionMetaItem {
            title: Some("kept-title".into()),
            manual: true,
            creation_source: None,
        }))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::Route(RouteItem {
            provider: "kept-provider".into(),
            model: "kept-model".into(),
            thinking: None,
        }))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_agent_message_survives_compact() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, probe) = scripted_session(
        dir.path(),
        "compact.jsonl",
        vec![
            ScriptedResponse::Events(vec![summary_event()]),
            completed("next-parent"),
        ],
        None,
    )
    .await;
    seed_compact_history(&handle).await;
    let early = handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-early",
            Some("turn-early"),
            "early-notice-body",
        ))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::user("later-user"))
        .await
        .unwrap();
    handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-tail",
            Some("turn-tail"),
            "tail-notice-body",
        ))
        .await
        .unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert!(timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .unwrap());
    let items = handle.items().await.unwrap();
    let msgs = parent_messages(&items);
    assert!(!msgs.iter().any(|m| m.body == "early-notice-body"));
    assert_eq!(
        msgs.iter().filter(|m| m.body == "tail-notice-body").count(),
        1
    );
    let captured = format!("{:?}", probe.captured_requests());
    assert_eq!(captured.matches("early-notice-body").count(), 1);
    assert!(!captured.contains("tail-notice-body"));
    assert!(items.iter().any(|item| matches!(item, ConversationItem::SessionMeta(meta) if meta.title.as_deref() == Some("kept-title"))));
    assert!(items.iter().any(
        |item| matches!(item, ConversationItem::Route(route) if route.provider == "kept-provider")
    ));
    let replay = handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-early-dup",
            Some("turn-early"),
            "ignored",
        ))
        .await
        .unwrap();
    assert_eq!(replay.notice_seq, early.notice_seq);
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "after-compact".into(),
        text: "continue".into(),
        image_spans: Vec::new(),
        route: shell::FollowUpRoute::Queue,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), rx)
        .await
        .expect("next")
        .unwrap();
    let next = format!("{:?}", probe.captured_requests());
    assert_eq!(next.matches("tail-notice-body").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_agent_message_enters_summary_when_working_tail_exceeds_budget() {
    const MARKER: &str = "CHILD_RESULT_MUST_SURVIVE_COMPACT";
    let dir = tempfile::tempdir().unwrap();
    let (handle, probe) = compact_session(
        dir.path(),
        "tail-budget.jsonl",
        vec![completed(&format!(
            "<summary>\n{MARKER}\n{}\n</summary>",
            "y".repeat(520)
        ))],
        256_000,
    )
    .await;
    seed_compact_history(&handle).await;
    handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-tail-drop",
            Some("turn-tail-drop"),
            MARKER,
        ))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::assistant("x".repeat(65_000), Vec::new()))
        .await
        .unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert!(timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .unwrap());
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 1);
    assert!(format!("{:?}", requests[0].items).contains(MARKER));
    let items = handle.items().await.unwrap();
    assert!(!parent_messages(&items).iter().any(|m| m.body == MARKER));
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains(MARKER)
    )));
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_agent_message_enters_summary_when_final_fit_drops_it() {
    const MARKER: &str = "CHILD_RESULT_MUST_SURVIVE_FINAL_FIT";
    let dir = tempfile::tempdir().unwrap();
    let first_summary = format!("<summary>\n{}\n</summary>", "y".repeat(3_500));
    let second_summary = format!("<summary>\n{MARKER}\n{}\n</summary>", "y".repeat(520));
    let (handle, probe) = compact_session(
        dir.path(),
        "fitted-tail.jsonl",
        vec![completed(&first_summary), completed(&second_summary)],
        17_000,
    )
    .await;
    seed_compact_history(&handle).await;
    handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-final-fit",
            Some("final-fit-tail"),
            MARKER,
        ))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::assistant("x".repeat(56_001), Vec::new()))
        .await
        .unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert!(timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .unwrap());
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2, "a lost message requires a fresh summary");
    assert!(!format!("{:?}", requests[0].items).contains(MARKER));
    assert!(format!("{:?}", requests[1].items).contains(MARKER));
    let items = handle.items().await.unwrap();
    assert!(!parent_messages(&items).iter().any(|m| m.body == MARKER));
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains(MARKER)
    )));
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_agent_message_survives_compact_when_summary_input_cannot_fit() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, probe) = compact_session(
        dir.path(),
        "notice-input-too-large.jsonl",
        vec![ScriptedResponse::Events(vec![summary_event()])],
        4_000,
    )
    .await;
    seed_compact_history(&handle).await;
    let body = "n".repeat(20 * 1024);
    let receipt = handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-large",
            Some("large-summary-input"),
            &body,
        ))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::assistant("x".repeat(64_001), Vec::new()))
        .await
        .unwrap();
    let original = handle.items().await.unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let error = timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .expect_err("compaction must fail rather than omit an unsummarized message");
    assert!(
        error.to_ascii_lowercase().contains("context window"),
        "{error}"
    );
    let after = handle.items().await.unwrap();
    assert_eq!(after, original);
    assert!(parent_messages(&after)
        .iter()
        .any(|m| m.notice_seq == receipt.notice_seq && m.body == body));
    assert!(probe.captured_requests().is_empty());
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_agent_message_survives_compact_race() {
    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (handle, probe) = compact_session(
        dir.path(),
        "race.jsonl",
        vec![ScriptedResponse::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![summary_event()],
        }],
        256_000,
    )
    .await;
    seed_compact_history(&handle).await;
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("summarizer");
    let kept = handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-during",
            Some("during"),
            "during-notice",
        ))
        .await
        .unwrap();
    release.notify_waiters();
    assert!(timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .unwrap());
    let items = handle.items().await.unwrap();
    assert_eq!(
        parent_messages(&items)
            .iter()
            .filter(|m| m.notice_seq == kept.notice_seq)
            .count(),
        1
    );
    let _ = probe;

    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (handle, _) = compact_session(
        dir.path(),
        "mutate.jsonl",
        vec![ScriptedResponse::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![summary_event()],
        }],
        256_000,
    )
    .await;
    seed_compact_history(&handle).await;
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("summarizer");
    let kept = handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-race",
            Some("race"),
            "race-notice",
        ))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::user("race-user"))
        .await
        .unwrap();
    release.notify_waiters();
    let error = timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .unwrap_err();
    assert!(error.to_ascii_lowercase().contains("concurrent"), "{error}");
    assert!(parent_messages(&handle.items().await.unwrap())
        .iter()
        .any(|m| m.notice_seq == kept.notice_seq));

    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (handle, _) = compact_session(
        dir.path(),
        "size.jsonl",
        vec![ScriptedResponse::Gated {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            events: vec![summary_event()],
        }],
        4_000,
    )
    .await;
    seed_compact_history(&handle).await;
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("summarizer");
    let huge = "h".repeat(8 * 1024);
    let kept = handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-huge",
            Some("huge"),
            &huge,
        ))
        .await
        .unwrap();
    release.notify_waiters();
    let error = timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .unwrap_err();
    assert!(
        error.to_ascii_lowercase().contains("size")
            || error.to_ascii_lowercase().contains("exceed"),
        "{error}"
    );
    assert!(parent_messages(&handle.items().await.unwrap())
        .iter()
        .any(|m| m.notice_seq == kept.notice_seq));

    let dir = tempfile::tempdir().unwrap();
    let (handle, _) = compact_session(
        dir.path(),
        "fault.jsonl",
        vec![ScriptedResponse::Events(vec![summary_event()])],
        256_000,
    )
    .await;
    seed_compact_history(&handle).await;
    let kept = handle
        .append_agent_message(msg_draft(
            "sess-1",
            "/root/agent_1",
            "msg-fault",
            Some("fault"),
            "fault-notice",
        ))
        .await
        .unwrap();
    chat::persist_fault::fail_atomic_replace_for(handle.session_path());
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert!(timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap()
        .is_err());
    assert!(parent_messages(&handle.items().await.unwrap())
        .iter()
        .any(|m| m.notice_seq == kept.notice_seq));
    let _ = PathBuf::new();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_overlapping_queue_submits_return_distinct_ids() {
    let fixture = ParentFixture::boot_with_scripts(
        1,
        vec![vec![
            completed("init"),
            completed("left-answer"),
            completed("right-answer"),
        ]],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "initial",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/initial", AgentStatus::Completed).await;
    let left_m = manager.clone();
    let right_m = manager.clone();
    let left_root = root_id.clone();
    let right_root = root_id.clone();
    let left = tokio::spawn(async move {
        left_m
            .send_agent_message(
                &left_root,
                "/root/initial",
                AgentMessageMode::Queue,
                "left-body".into(),
                Some("turn-1"),
                "call-left",
                &CancellationToken::new(),
            )
            .await
    });
    let right = tokio::spawn(async move {
        right_m
            .send_agent_message(
                &right_root,
                "/root/initial",
                AgentMessageMode::Queue,
                "right-body".into(),
                Some("turn-1"),
                "call-right",
                &CancellationToken::new(),
            )
            .await
    });
    let left_res = timeout(Duration::from_secs(3), left)
        .await
        .expect("left")
        .unwrap()
        .unwrap();
    let right_res = timeout(Duration::from_secs(3), right)
        .await
        .expect("right")
        .unwrap()
        .unwrap();
    assert_ne!(left_res.message_id, right_res.message_id);
    wait_status(&manager, "/root/initial", AgentStatus::Completed).await;
    wait_until(|| {
        let t = child_text(&fixture);
        t.contains("left-body") && t.contains("right-body")
    })
    .await;
    assert!(lookup_by_path(&manager, "/root/initial").await.resident);
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_concurrent_reload_starts_one_actor() {
    let fixture = ParentFixture::boot_with_scripts(
        1,
        vec![
            vec![completed("first")],
            vec![completed("reloaded"), completed("follow")],
        ],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "initial",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/initial", AgentStatus::Completed).await;
    manager.shutdown_descendants().await.expect("unload");
    assert!(!lookup_by_path(&manager, "/root/initial").await.resident);
    let left_m = manager.clone();
    let right_m = manager.clone();
    let left_root = root_id.clone();
    let right_root = root_id.clone();
    let left = tokio::spawn(async move {
        left_m
            .send_agent_message(
                &left_root,
                "/root/initial",
                AgentMessageMode::Queue,
                "reload-left".into(),
                Some("turn-1"),
                "call-rl-left",
                &CancellationToken::new(),
            )
            .await
    });
    let right = tokio::spawn(async move {
        right_m
            .send_agent_message(
                &right_root,
                "/root/initial",
                AgentMessageMode::Queue,
                "reload-right".into(),
                Some("turn-1"),
                "call-rl-right",
                &CancellationToken::new(),
            )
            .await
    });
    let left_res = timeout(Duration::from_secs(3), left)
        .await
        .expect("left join")
        .unwrap()
        .unwrap();
    let right_res = timeout(Duration::from_secs(3), right)
        .await
        .expect("right join")
        .unwrap()
        .unwrap();
    assert_ne!(left_res.message_id, right_res.message_id);
    assert_eq!(fixture.observed.lock().expect("observed").len(), 2);
    assert!(lookup_by_path(&manager, "/root/initial").await.resident);
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_aborted_reload_shuts_the_child_down() {
    let fixture = ParentFixture::boot_with_scripts(1, vec![vec![completed("first")]]).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "initial",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/initial", AgentStatus::Completed).await;
    manager.shutdown_descendants().await.expect("unload");
    let pause = SpawnTestGate::new(SpawnPause::AfterActorCreated);
    manager.set_test_gate(Some(pause.clone()));
    let task_m = manager.clone();
    let task_root = root_id.clone();
    let task = tokio::spawn(async move {
        task_m
            .send_agent_message(
                &task_root,
                "/root/initial",
                AgentMessageMode::Queue,
                "reload-me".into(),
                Some("turn-1"),
                "call-abort-reload",
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("reload parked");
    let probe = fixture.observed.lock().expect("observed")[1].probe.clone();
    assert!(!probe.exited());
    task.abort();
    let _ = task.await;
    pause.release.notify_waiters();
    manager.set_test_gate(None);
    wait_until(|| probe.exited()).await;
    let snap = lookup_by_path(&manager, "/root/initial").await;
    assert!(
        !snap.resident,
        "aborted uncommitted reload must not stay resident: {snap:?}"
    );
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_shutdown_waits_for_paused_reload_cleanup() {
    let fixture = ParentFixture::boot_with_scripts(1, vec![vec![completed("first")]]).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "initial",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/initial", AgentStatus::Completed).await;
    manager.shutdown_descendants().await.expect("unload");
    let pause = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    manager.set_test_gate(Some(pause.clone()));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(shell::session::ShutdownTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        fail_with: None,
    });
    let task_m = manager.clone();
    let task_root = root_id.clone();
    let _reload = tokio::spawn(async move {
        task_m
            .send_agent_message(
                &task_root,
                "/root/initial",
                AgentMessageMode::Queue,
                "reload-me".into(),
                Some("turn-1"),
                "call-sd-pause",
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("reload parked");
    let probe = fixture.observed.lock().expect("observed")[1].probe.clone();
    assert!(!probe.exited());
    pause.release.notify_waiters();
    manager.set_test_gate(None);
    let sd_m = manager.clone();
    let mut shutdown_task = tokio::spawn(async move { sd_m.on_host_shutdown_flush().await });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("child shutdown held");
    tokio::select! {
        biased;
        result = &mut shutdown_task => panic!("shutdown returned while the actor was still up: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    assert!(!probe.exited());
    release.notify_waiters();
    let report = timeout(Duration::from_secs(3), shutdown_task)
        .await
        .expect("shutdown")
        .expect("join")
        .expect("cleanup finished");
    assert!(report.is_clean(), "{report:?}");
    wait_until(|| probe.exited()).await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_shutdown_keeps_finished_agent_resumable() {
    let fixture = ParentFixture::boot_with(1, vec![completed("finished-body")]).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "finish_then_stop",
            "finish".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/finish_then_stop", AgentStatus::Completed).await;
    let report = manager.on_host_shutdown_flush().await.expect("flush");
    assert!(report.is_clean(), "{report:?}");
    let snap = lookup_by_path(&manager, "/root/finish_then_stop").await;
    assert_eq!(snap.status, AgentStatus::Completed);
    assert!(snap.resumable, "{snap:?}");
    assert!(!snap.resident);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_steer_after_last_inject_keeps_its_own_id() {
    let running_started = Arc::new(Notify::new());
    let running_release = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        1,
        vec![
            gated(
                Arc::clone(&running_started),
                Arc::clone(&running_release),
                "first-answer",
            ),
            completed("follow-answer"),
        ],
    )
    .await;
    fixture.open_idle_checkpoint();
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "late_steer",
            "late-steer".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let child_sid = manager
        .resolve_target(&root_id, "/root/late_steer")
        .unwrap();
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("child sampling");
    let pause_at = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    manager.set_child_inject_test_pause(
        &child_sid,
        Some(InjectTestPause {
            after_lease: None,
            after_persist: None,
            after_empty_lease: Some(Arc::clone(&pause_at)),
            after_usage: None,
            after_config_commit: None,
            resume: Arc::clone(&resume),
        }),
    );
    running_release.notify_waiters();
    timeout(Duration::from_secs(3), pause_at.notified())
        .await
        .expect("final empty lease");
    let late = manager
        .send_agent_message(
            &root_id,
            "/root/late_steer",
            AgentMessageMode::Steer,
            "after-window".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("late steer");
    manager.set_child_inject_test_pause(&child_sid, None);
    resume.notify_waiters();
    wait_status(&manager, "/root/late_steer", AgentStatus::Completed).await;
    let msgs = timeout(Duration::from_secs(3), async {
        loop {
            let m = parent_messages(&fixture.handle.items().await.unwrap());
            if m.iter().any(|x| x.body == "first-answer")
                && m.iter().any(|x| x.body == "follow-answer")
            {
                return m;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both turns delivered");
    assert!(msgs.iter().any(|m| m.body == "first-answer"));
    assert!(msgs.iter().any(|m| m.body == "follow-answer"));
    let _ = late;
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_delayed_notice_keeps_the_newer_segment_running() {
    let a_start = Arc::new(Notify::new());
    let a_release = Arc::new(Notify::new());
    let b_start = Arc::new(Notify::new());
    let b_release = Arc::new(Notify::new());
    let c_start = Arc::new(Notify::new());
    let c_release = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        1,
        vec![
            gated(Arc::clone(&a_start), Arc::clone(&a_release), "seg-a"),
            gated(Arc::clone(&b_start), Arc::clone(&b_release), "seg-b"),
            gated(Arc::clone(&c_start), Arc::clone(&c_release), "seg-c"),
        ],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "worker",
            "a".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), a_start.notified())
        .await
        .expect("a started");

    let hold = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    manager.set_terminal_route_gate(Some(hold.clone()));
    manager
        .send_agent_message(
            &root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "b".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("queue b");
    a_release.notify_one();
    timeout(Duration::from_secs(3), b_start.notified())
        .await
        .expect("b started");

    manager
        .send_agent_message(
            &root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "c".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("queue c");
    b_release.notify_one();
    timeout(Duration::from_secs(3), c_start.notified())
        .await
        .expect("c started");

    // Wait until delayed terminal delivery tasks for segments a and b are parked on `hold`
    // while segment c is actively running, then release them before letting segment c finish.
    timeout(Duration::from_secs(3), async {
        while hold.entered_count.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("earlier segments parked in terminal route");
    manager.set_terminal_route_gate(None);
    hold.release.notify_waiters();

    let mut combined_wait = String::new();
    timeout(Duration::from_secs(3), async {
        loop {
            let waited = manager
                .wait_agent(&root_id, Some(200), &CancellationToken::new())
                .await
                .expect("wait");
            if !waited.timed_out {
                combined_wait.push_str(&waited.message);
                combined_wait.push('\n');
            }
            if combined_wait.matches("turn_result").count() >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("delayed TurnResults delivered to parent");

    let snap = lookup_by_path(&manager, "/root/worker").await;
    assert_eq!(snap.status, AgentStatus::Running);
    assert_eq!(snap.task_line.as_deref(), Some("c"));
    assert_ne!(snap.message.as_deref(), Some("seg-a"));
    assert_ne!(snap.message.as_deref(), Some("seg-b"));
    let listed = manager.list_agents(&root_id, None).await.expect("list");
    let row = listed
        .agents
        .iter()
        .find(|row| row.agent_name == "/root/worker")
        .expect("listed");
    assert_eq!(row.agent_status, AgentStatus::Running);

    c_release.notify_one();
    let done = timeout(Duration::from_secs(3), async {
        loop {
            let row = lookup_by_path(&manager, "/root/worker").await;
            if row.status == AgentStatus::Completed && row.message.as_deref() == Some("seg-c") {
                return row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("final segment completed");
    assert_eq!(done.message.as_deref(), Some("seg-c"));
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

struct ToggleFailResolver {
    inner: KeepTemplateResolver,
    fail: Arc<AtomicBool>,
}

#[async_trait]
impl ChildConfigResolver for ToggleFailResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(ReloadConfigError::ConfigChanged);
        }
        self.inner.resolve(saved).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_cancelled_reload_becomes_a_tombstone() {
    let fixture = ParentFixture::boot_with_scripts(
        1,
        vec![
            vec![completed("first")],
            vec![ScriptedResponse::HangUntilCancel],
        ],
    )
    .await;
    fixture.open_checkpoint().await;
    let template = fixture.handle.snapshot_for_subagent().await.unwrap();
    let fail_reload = Arc::new(AtomicBool::new(false));
    let resolver: Arc<dyn ChildConfigResolver> = Arc::new(ToggleFailResolver {
        inner: KeepTemplateResolver(template),
        fail: Arc::clone(&fail_reload),
    });
    let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
    let manager = fixture.manager_with_boot(SubagentBoot::empty(store.clone()), resolver);
    let root_id = fixture.handle.session_id();

    // Part 1: cancelling an accepted V2 reload at BeforeAcceptObserve returns Cancelled while
    // keeping the accepted turn durable once on disk without creating a false tombstone.
    manager
        .spawn_agent(
            &root_id,
            "worker",
            "first".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/worker", AgentStatus::Completed).await;
    manager.shutdown_descendants().await.expect("unload");

    let observe = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    manager.set_test_gate(Some(observe.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_m = manager.clone();
    let task_root = root_id.clone();
    let waiter = tokio::spawn(async move {
        task_m
            .send_agent_message(
                &task_root,
                "/root/worker",
                AgentMessageMode::Queue,
                "accepted-reload".into(),
                Some("turn-1"),
                "call-accept-then-cancel",
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), observe.entered.notified())
        .await
        .expect("parked before accept observe");
    let worker_path = lookup_by_path(&manager, "/root/worker")
        .await
        .session_path
        .expect("worker path");
    wait_until(|| {
        std::fs::read_to_string(&worker_path)
            .unwrap_or_default()
            .contains("accepted-reload")
    })
    .await;
    cancel.cancel();
    observe.release.notify_waiters();
    manager.set_test_gate(None);
    assert_eq!(
        timeout(Duration::from_secs(3), waiter)
            .await
            .expect("join")
            .unwrap(),
        Err(SubagentError::Cancelled)
    );
    let transcript = std::fs::read_to_string(&worker_path).expect("transcript");
    assert_eq!(transcript.matches("accepted-reload").count(), 1);
    assert!(lookup_by_path(&manager, "/root/worker").await.resident);
    manager
        .shutdown_descendants()
        .await
        .expect("settle accepted reload");

    // Part 2: when a reload fails config resolution, V2 persists a non-resumable tombstone
    // (`reload_failure`), survives subsequent shutdown sweeps, and rejects further wakes.
    fail_reload.store(true, Ordering::SeqCst);
    let err = manager
        .send_agent_message(
            &root_id,
            "/root/worker",
            AgentMessageMode::Steer,
            "fail-reload".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("config_changed reload must fail");
    assert_eq!(err, SubagentError::NotResumable("config_changed".into()));

    let tomb = lookup_by_path(&manager, "/root/worker").await;
    assert!(!tomb.resident);
    assert!(!tomb.resumable);
    assert_eq!(tomb.reload_failure.as_deref(), Some("config_changed"));

    manager
        .shutdown_descendants()
        .await
        .expect("shutdown retains tombstone");
    let after_shutdown = lookup_by_path(&manager, "/root/worker").await;
    assert!(!after_shutdown.resumable);
    assert_eq!(
        after_shutdown.reload_failure.as_deref(),
        Some("config_changed")
    );
    let persisted = store
        .read_record(&tomb.session_id)
        .expect("persisted record");
    assert!(!persisted.resumable);
    assert_eq!(
        persisted.reload_failure,
        Some(ReloadConfigError::ConfigChanged)
    );

    let retry = manager
        .send_agent_message(
            &root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "still-tombstone".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(
        retry,
        Err(SubagentError::NotResumable("config_changed".into()))
    );
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_delete_collects_a_running_child() {
    let fixture = ParentFixture::boot_with(1, vec![ScriptedResponse::HangUntilCancel]).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "run",
            "run".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let result = timeout(Duration::from_secs(5), fixture.handle.delete()).await;
    assert!(
        matches!(result, Ok(Ok(()))),
        "delete must finish while the child stops cleanly: {result:?}"
    );
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_does_not_restart_its_deadline() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "timer",
            "timer".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    wait_status(&manager, "/root/timer", AgentStatus::Completed).await;
    let _ = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .unwrap();

    let gate = SpawnTestGate::new(SpawnPause::BeforeTaint);
    manager.set_wait_hooks(WaitTestHooks {
        after_recheck_before_park: Some(gate.clone()),
        ..WaitTestHooks::default()
    });
    let reached = gate.entered.notified();
    tokio::pin!(reached);
    reached.as_mut().enable();
    let waiter = {
        let manager = manager.clone();
        let root_id = root_id.clone();
        tokio::spawn(async move {
            let begin = std::time::Instant::now();
            let result = manager
                .wait_agent(&root_id, Some(400), &CancellationToken::new())
                .await;
            (begin.elapsed(), result)
        })
    };
    timeout(Duration::from_secs(3), &mut reached)
        .await
        .expect("parked");
    manager.set_wait_hooks(WaitTestHooks::default());
    tokio::time::sleep(Duration::from_millis(250)).await;
    let child_sid = manager.resolve_target(&root_id, "/root/timer").unwrap();
    manager
        .send_agent_message(
            &child_sid,
            "/root",
            AgentMessageMode::Note,
            "claimed by another".into(),
            None,
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let consumed = manager
        .wait_agent(&root_id, Some(1), &CancellationToken::new())
        .await
        .expect("claim");
    assert!(!consumed.timed_out);
    gate.release.notify_waiters();
    let (elapsed, result) = timeout(Duration::from_secs(2), waiter)
        .await
        .expect("waiter")
        .expect("join");
    let result = result.expect("wait");
    assert!(result.timed_out, "{result:?}");
    assert!(
        elapsed < Duration::from_millis(550),
        "activity claimed by another waiter restarted the deadline: {elapsed:?}"
    );
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_case_alias_cannot_create_a_second_actor() {
    let fixture = ParentFixture::boot_with(1, vec![ScriptedResponse::HangUntilCancel]).await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "original",
            "original".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let result = manager
        .send_agent_message(
            &root_id,
            "/root/ORIGINAL",
            AgentMessageMode::Queue,
            "alias must not run".into(),
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await;
    let actors = fixture.factory.create_count();
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
    assert!(
        matches!(result, Err(SubagentError::InvalidArguments(_))),
        "{result:?}"
    );
    assert_eq!(actors, 1, "case-changed path created a second actor");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_rejected_reload_preserves_the_last_turn() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = manager_with_template(&fixture).await;
    let root_id = fixture.handle.session_id();
    manager
        .spawn_agent(
            &root_id,
            "first",
            "first".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-1"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    wait_status(&manager, "/root/first", AgentStatus::Completed).await;
    manager.shutdown_descendants().await.unwrap();
    let original = lookup_by_path(&manager, "/root/first").await;
    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    manager.set_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let task_m = manager.clone();
    let task_root = root_id.clone();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        task_m
            .send_agent_message(
                &task_root,
                "/root/first",
                AgentMessageMode::Queue,
                "never-accepted".into(),
                Some("turn-1"),
                "call-rej-reload",
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    cancel.cancel();
    gate.release.notify_waiters();
    manager.set_test_gate(None);
    let result = timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, Err(SubagentError::Cancelled));
    let after = lookup_by_path(&manager, "/root/first").await;
    let transcript = std::fs::read_to_string(after.session_path.clone().unwrap()).unwrap();
    assert!(!transcript.contains("never-accepted"));
    assert_eq!(after.status, AgentStatus::Completed);
    assert!(after.resumable);
    assert_eq!(after.last_turn_id, original.last_turn_id);
    let _ = manager.shutdown_descendants().await;
    fixture.release_turn.notify_waiters();
}
