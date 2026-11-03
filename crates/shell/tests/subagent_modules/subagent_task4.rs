use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chat::usage::{meta_path_for, read_meta};
use protocol::{
    ConversationItem, ConversationResponse, RouteItem, SessionMetaItem, SubagentNoticeDraft,
    SubagentNoticeItem, SubagentNoticeStatus, TokenUsage, UsageCompleteness,
};
use sampler::{scripted_handle_with_limits, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    AgentHost, InjectTestPause, NoticeAnnounceHold, NoticePublishHold, SessionCommand,
    SessionWiring, SpawnPause, SpawnTestGate, SubagentAcceptSendHold, SubagentError,
    SubagentManager, SubagentStatus, WaitTestHooks,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::SubagentDelivery;

use super::{
    agent_definition, completed, has_subagent_taint, scripted_session, summary_event, wait_until,
    ParentFixture,
};

const QUEUE_PREFIX: &str = "The parent agent queued a follow-up task:";
const STEER_PREFIX: &str = "The parent agent sent a follow-up while you were working:";
const CANCELLED_BODY: &str = "The turn was cancelled.";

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
    }
    parts.join("\n")
}

fn parent_notices(items: &[ConversationItem]) -> Vec<SubagentNoticeItem> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::SubagentNotice(notice) => Some(notice.clone()),
            _ => None,
        })
        .collect()
}

async fn wait_status(
    manager: &SubagentManager,
    id: &str,
    status: SubagentStatus,
) -> tools::SubagentSnapshot {
    let manager = manager.clone();
    let id = id.to_string();
    timeout(Duration::from_secs(3), async move {
        loop {
            if let Ok(snap) = manager.lookup(&id) {
                if snap.status == status {
                    return snap;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("status")
}

async fn wait_completed_submission(manager: &SubagentManager, id: &str, submission: &str) {
    timeout(Duration::from_secs(3), async {
        loop {
            if manager.lookup(id).is_ok_and(|snapshot| {
                snapshot.status == SubagentStatus::Completed
                    && snapshot.submission_id.as_deref() == Some(submission)
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the specific child submission must complete");
}

async fn notice_rows(manager: &SubagentManager) -> tools::SubagentWaitResult {
    let manager = manager.clone();
    timeout(Duration::from_secs(3), async move {
        loop {
            let result = manager
                .wait(0, &CancellationToken::new())
                .await
                .expect("claim");
            if !result.updated.is_empty() {
                return result;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait")
}

fn draft(agent: &str, submission: &str, message: &str) -> SubagentNoticeDraft {
    SubagentNoticeDraft {
        agent_id: agent.into(),
        status: SubagentNoticeStatus::Completed,
        submission_id: submission.into(),
        message: message.into(),
        result_truncated: false,
    }
}

async fn append_notice(
    handle: &shell::SessionHandle,
    notice: SubagentNoticeDraft,
) -> Result<protocol::SubagentNoticeReceipt, String> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::AppendSubagentNotice {
        notice: notice.into(),
        before_announce: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), rx)
        .await
        .expect("notice reply")
        .expect("actor")
}

fn accept_hold() -> (
    SubagentAcceptSendHold,
    Arc<Notify>,
    Arc<Notify>,
    Arc<Notify>,
) {
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let sent = Arc::new(Notify::new());
    (
        SubagentAcceptSendHold {
            after_sent: None,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
            sent: Arc::clone(&sent),
        },
        reached,
        release,
        sent,
    )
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
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("initial".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    let done = wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let submission_1 = done.submission_id.clone().expect("s1");
    assert_eq!(submission_1, spawned.submission_id);
    assert!(done.resident && done.reloadable);
    let first_notice = parent_notices(&fixture.handle.items().await.unwrap());
    assert_eq!(first_notice.len(), 1);
    assert_eq!(first_notice[0].submission_id, submission_1);
    assert_eq!(first_notice[0].message, "first-answer");
    assert_eq!(first_notice[0].status, SubagentNoticeStatus::Completed);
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
        .send_message(
            &spawned.agent_id,
            "   ".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect_err("blank");
    assert!(matches!(blank, SubagentError::InvalidArguments(_)));
    let missing = manager
        .send_message(
            "missing-agent",
            "hello".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect_err("missing");
    assert_eq!(missing, SubagentError::NotFound);

    let submission_2 = manager
        .send_message(
            &spawned.agent_id,
            "while-running".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("idle steer");
    assert_ne!(submission_2, submission_1);
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("running segment started");
    let running = manager.lookup(&spawned.agent_id).unwrap();
    assert_eq!(running.status, SubagentStatus::Running);
    assert_eq!(
        running.submission_id.as_deref(),
        Some(submission_2.as_str())
    );

    let submission_3 = manager
        .send_message(
            &spawned.agent_id,
            "queued-body".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue");
    assert_ne!(submission_3, submission_2);
    {
        let mut queued_pending = std::pin::pin!(queued_started.notified());
        assert!(matches!(
            super::poll_once(queued_pending.as_mut()),
            std::task::Poll::Pending
        ));
    }
    let merged = manager
        .send_message(
            &spawned.agent_id,
            "merged-steer".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("merged steer");
    assert_eq!(merged, submission_2);
    let still = manager.lookup(&spawned.agent_id).unwrap();
    assert_eq!(still.status, SubagentStatus::Running);
    assert_eq!(still.submission_id.as_deref(), Some(submission_2.as_str()));
    assert_eq!(
        parent_notices(&fixture.handle.items().await.unwrap())
            .iter()
            .filter(|notice| notice.submission_id == submission_2)
            .count(),
        0
    );

    running_release.notify_waiters();
    timeout(Duration::from_secs(3), queued_started.notified())
        .await
        .expect("queued segment");
    let next = manager.lookup(&spawned.agent_id).unwrap();
    assert_eq!(next.status, SubagentStatus::Running);
    assert_eq!(next.submission_id.as_deref(), Some(submission_3.as_str()));
    let notices = parent_notices(&fixture.handle.items().await.unwrap());
    let segment_2: Vec<_> = notices
        .iter()
        .filter(|notice| notice.submission_id == submission_2)
        .collect();
    assert_eq!(segment_2.len(), 1);
    assert_eq!(segment_2[0].status, SubagentNoticeStatus::Completed);
    assert_eq!(segment_2[0].message, "after-steer-answer");
    let transcript = child_text(&fixture);
    assert!(transcript.contains(QUEUE_PREFIX), "{transcript}");
    assert!(transcript.contains("queued-body"), "{transcript}");
    assert!(transcript.contains(STEER_PREFIX), "{transcript}");
    assert!(transcript.contains("merged-steer"), "{transcript}");
    assert!(next.resident && next.reloadable);

    queued_release.notify_waiters();
    wait_completed_submission(&manager, &spawned.agent_id, &submission_3).await;
    let idle_queue = manager
        .send_message(
            &spawned.agent_id,
            "idle-queue".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("idle queue");
    assert_ne!(idle_queue, submission_3);
    wait_completed_submission(&manager, &spawned.agent_id, &idle_queue).await;
    let idle_steer = manager
        .send_message(
            &spawned.agent_id,
            "idle-steer".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("idle steer");
    assert_ne!(idle_steer, idle_queue);
    wait_completed_submission(&manager, &spawned.agent_id, &idle_steer).await;
    let transcript = child_text(&fixture);
    assert!(transcript.contains(&format!("{QUEUE_PREFIX}\n\nidle-queue")));
    assert!(transcript.contains("idle-steer"));
    assert!(!transcript.contains(&format!("{QUEUE_PREFIX}\n\nidle-steer")));
    let listed = manager.list().await.unwrap();
    assert_eq!(listed.agents.len(), 1);
    assert!(listed.agents[0].resident);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_cancel_before_accept() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("resident".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let (hold, reached, release, _sent) = accept_hold();
    manager.set_resident_accept_send_hold(&spawned.agent_id, Some(hold));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let agent_id = spawned.agent_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .send_message(
                &agent_id,
                "do-not-accept".into(),
                SubagentDelivery::Steer,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("held before accept");
    assert!(has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    assert!(!child_text(&fixture).contains("do-not-accept"));
    cancel.cancel();
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("cancel join")
        .unwrap();
    assert_eq!(error, Err(SubagentError::Cancelled));
    release.notify_waiters();
    tokio::task::yield_now().await;
    assert!(!child_text(&fixture).contains("do-not-accept"));
    assert!(has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));

    let persisted = fixture.finish_turn().await;
    assert!(has_subagent_taint(&persisted));
    fixture.open_checkpoint().await;
    let (hold, reached, release, _sent) = accept_hold();
    manager.set_resident_accept_send_hold(&spawned.agent_id, Some(hold));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let agent_id = spawned.agent_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .send_message(
                &agent_id,
                "fresh-checkpoint".into(),
                SubagentDelivery::Queue,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("fresh hold");
    assert!(has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    cancel.cancel();
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("fresh cancel")
        .unwrap();
    assert_eq!(error, Err(SubagentError::Cancelled));
    release.notify_waiters();
    assert!(
        has_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default()),
        "a resident still taints this turn after the unaccepted follow-up"
    );
    assert!(!child_text(&fixture).contains("fresh-checkpoint"));
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_generation_rollback_lets_spawn_commit() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("first".into(), &CancellationToken::new())
        .await
        .expect("first");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    let pause = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    manager.set_spawn_test_gate(Some(pause.clone()));
    let manager_b = manager.clone();
    let task_b = tokio::spawn(async move {
        manager_b
            .spawn("second".into(), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("spawn b parked");
    let (hold, reached, release, _sent) = accept_hold();
    manager.set_resident_accept_send_hold(&spawned.agent_id, Some(hold));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let agent_id = spawned.agent_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .send_message(
                &agent_id,
                "bumps-generation".into(),
                SubagentDelivery::Steer,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("follow-up held");
    cancel.cancel();
    assert_eq!(
        timeout(Duration::from_secs(3), task)
            .await
            .expect("join")
            .unwrap(),
        Err(SubagentError::Cancelled)
    );
    release.notify_waiters();
    pause.release.notify_waiters();
    let second = timeout(Duration::from_secs(3), task_b)
        .await
        .expect("spawn b")
        .unwrap()
        .expect("generation rolled back");
    assert_ne!(second.agent_id, spawned.agent_id);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_cancel_after_accept_keeps_running() {
    let fixture = ParentFixture::boot_with_turns(1).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("resident".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let observe = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    manager.set_spawn_test_gate(Some(observe.clone()));
    let (hold, reached, release, sent) = accept_hold();
    manager.set_resident_accept_send_hold(&spawned.agent_id, Some(hold));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let agent_id = spawned.agent_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .send_message(
                &agent_id,
                "accepted-text".into(),
                SubagentDelivery::Steer,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), observe.entered.notified())
        .await
        .expect("before observe");
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("accept hold");
    release.notify_waiters();
    timeout(Duration::from_secs(3), sent.notified())
        .await
        .expect("accept sent");
    cancel.cancel();
    observe.release.notify_waiters();
    assert_eq!(
        timeout(Duration::from_secs(3), task)
            .await
            .expect("join")
            .unwrap(),
        Err(SubagentError::Cancelled)
    );
    wait_until(|| child_text(&fixture).contains("accepted-text")).await;
    let snap = manager.lookup(&spawned.agent_id).expect("lookup");
    assert_eq!(
        snap.task_line.as_deref(),
        Some("accepted-text"),
        "an accepted follow-up must replace the shown task"
    );
    assert!(has_subagent_taint(
        &fixture.handle.open_checkpoint_taints().unwrap_or_default()
    ));
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_interrupt_keeps_running_when_input_remains() {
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
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("interrupt-me".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("child running");
    let queued = manager
        .send_message(
            &spawned.agent_id,
            "keep-going".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue");
    let interrupted = manager
        .interrupt(&spawned.agent_id)
        .await
        .expect("interrupt");
    assert_eq!(interrupted.previous_status, SubagentStatus::Running);
    assert_eq!(interrupted.status, SubagentStatus::Running);
    assert_ne!(interrupted.status, SubagentStatus::Interrupted);
    let snap = manager.lookup(&spawned.agent_id).unwrap();
    assert!(snap.resident && snap.reloadable);
    assert_eq!(snap.status, SubagentStatus::Running);
    timeout(Duration::from_secs(3), queued_started.notified())
        .await
        .expect("queued continued");
    let notices = parent_notices(&fixture.handle.items().await.unwrap());
    assert!(notices.iter().any(|notice| {
        notice.submission_id == spawned.submission_id
            && notice.status == SubagentNoticeStatus::Cancelled
            && notice.message == CANCELLED_BODY
    }));
    let waited = notice_rows(&manager).await;
    assert!(waited
        .updated
        .iter()
        .any(|row| { row.agent_id == spawned.agent_id && row.status == SubagentStatus::Running }));
    assert_eq!(
        manager
            .lookup(&spawned.agent_id)
            .unwrap()
            .submission_id
            .as_deref(),
        Some(queued.as_str())
    );
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_interrupt_idle_cancelled_is_idempotent() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fixture =
        ParentFixture::boot_with(1, vec![gated(started.clone(), release, "cancel-me")]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("alone".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("running");
    let first = manager
        .interrupt(&spawned.agent_id)
        .await
        .expect("interrupt");
    assert_eq!(first.previous_status, SubagentStatus::Running);
    assert_eq!(first.status, SubagentStatus::Cancelled);
    let snap = wait_status(&manager, &spawned.agent_id, SubagentStatus::Cancelled).await;
    assert!(snap.resident && snap.reloadable);
    assert_ne!(snap.status, SubagentStatus::Interrupted);
    let second = timeout(Duration::from_secs(1), manager.interrupt(&spawned.agent_id))
        .await
        .expect("second interrupt")
        .expect("idempotent");
    assert_eq!(second.previous_status, SubagentStatus::Cancelled);
    assert_eq!(second.status, SubagentStatus::Cancelled);
    let resumed = manager
        .send_message(
            &spawned.agent_id,
            "after-cancel".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("resume");
    assert_ne!(resumed, spawned.submission_id);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_reports_ids_without_bodies() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let timeout_fire = Arc::new(Notify::new());
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        timeout_fire: Some(Arc::clone(&timeout_fire)),
        ..WaitTestHooks::default()
    }));
    let spawned = manager
        .spawn("waiter".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let backlog = timeout(
        Duration::from_secs(1),
        manager.wait(10_000, &CancellationToken::new()),
    )
    .await
    .expect("backlog did not wait")
    .expect("wait");
    assert!(!backlog.timed_out && !backlog.interrupted && !backlog.truncated);
    assert_eq!(backlog.updated.len(), 1);
    assert_eq!(backlog.updated[0].agent_id, spawned.agent_id);
    assert_eq!(backlog.updated[0].status, SubagentStatus::Completed);
    let encoded = serde_json::to_string(&backlog).unwrap();
    assert!(!encoded.contains("child-ok"));
    let _ = timeout_fire;

    for index in 0..65 {
        append_notice(
            &fixture.handle,
            draft(
                &spawned.agent_id,
                &format!("extra-{index}"),
                "body-should-not-leak",
            ),
        )
        .await
        .expect("append");
    }
    let truncated = manager
        .wait(0, &CancellationToken::new())
        .await
        .expect("truncated");
    assert!(truncated.truncated);
    assert_eq!(truncated.updated.len(), 64);
    assert!(!truncated.timed_out);
    assert!(!serde_json::to_string(&truncated)
        .unwrap()
        .contains("body-should-not-leak"));
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_consumes_existing_notice() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("consumer".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let first = manager.wait(0, &CancellationToken::new()).await.unwrap();
    assert_eq!(first.updated.len(), 1);
    let second = manager.wait(0, &CancellationToken::new()).await.unwrap();
    assert!(second.updated.is_empty());
    assert!(!second.timed_out);

    let after = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        after_subscribe_before_recheck: Some(after.clone()),
        timeout_fire: Some(Arc::new(Notify::new())),
        ..WaitTestHooks::default()
    }));
    let task_manager = manager.clone();
    let task =
        tokio::spawn(async move { task_manager.wait(10_000, &CancellationToken::new()).await });
    timeout(Duration::from_secs(3), after.entered.notified())
        .await
        .expect("subscribed");
    append_notice(
        &fixture.handle,
        draft(&spawned.agent_id, "during-subscribe", "hidden"),
    )
    .await
    .unwrap();
    after.release.notify_waiters();
    let caught = timeout(Duration::from_secs(3), task)
        .await
        .expect("join")
        .unwrap()
        .unwrap();
    assert!(caught
        .updated
        .iter()
        .any(|row| row.agent_id == spawned.agent_id));
    assert!(!caught.timed_out);

    let on_timeout = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    let timeout_fire = Arc::new(Notify::new());
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        timeout_fire: Some(Arc::clone(&timeout_fire)),
        on_timeout_before_recheck: Some(on_timeout.clone()),
        ..WaitTestHooks::default()
    }));
    let task_manager = manager.clone();
    let task =
        tokio::spawn(async move { task_manager.wait(10_000, &CancellationToken::new()).await });
    timeout(Duration::from_secs(3), async {
        loop {
            if manager.live_supervisors() == manager.live_supervisors() {
                tokio::task::yield_now().await;
                if on_timeout
                    .entered_count
                    .load(std::sync::atomic::Ordering::SeqCst)
                    > 0
                {
                    return;
                }
            }
        }
    })
    .await
    .ok();
    timeout_fire.notify_waiters();
    timeout(Duration::from_secs(3), on_timeout.entered.notified())
        .await
        .expect("timeout gate");
    append_notice(
        &fixture.handle,
        draft(&spawned.agent_id, "beats-timeout", "hidden"),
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
    assert!(beat
        .updated
        .iter()
        .any(|row| row.agent_id == spawned.agent_id));

    manager.set_wait_test_hooks(Some(WaitTestHooks {
        timeout_fire: Some(Arc::new(Notify::new())),
        ..WaitTestHooks::default()
    }));
    let task_manager = manager.clone();
    let waiting =
        tokio::spawn(async move { task_manager.wait(10_000, &CancellationToken::new()).await });
    tokio::task::yield_now().await;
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
    assert!(interrupted.interrupted, "{interrupted:?}");
    assert!(interrupted.updated.is_empty());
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

    let immediate = manager.wait(0, &CancellationToken::new()).await.unwrap();
    assert!(!immediate.interrupted);
    assert!(!immediate.timed_out);

    let before = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        before_claim: Some(before.clone()),
        timeout_fire: Some(Arc::new(Notify::new())),
        ..WaitTestHooks::default()
    }));
    append_notice(
        &fixture.handle,
        draft(&spawned.agent_id, "unclaimed", "hidden"),
    )
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task = tokio::spawn(async move { task_manager.wait(10_000, &task_cancel).await });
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
    manager.set_wait_test_hooks(None);
    let still = manager.wait(0, &CancellationToken::new()).await.unwrap();
    assert_eq!(still.updated.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_reads_subagent_notice_terminal_status() {
    let started = Arc::new(Notify::new());
    let release_child = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        1,
        vec![gated(
            Arc::clone(&started),
            Arc::clone(&release_child),
            "segment-done",
        )],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let parked = Arc::new(Notify::new());
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        ..WaitTestHooks::default()
    }));
    let announced = Arc::new(Notify::new());
    let release_announce = Arc::new(Notify::new());
    manager.set_notice_announce_hold(Some(NoticeAnnounceHold {
        announced: Arc::clone(&announced),
        release: Arc::clone(&release_announce),
    }));
    let _release_announce = NotifyOnDrop(Arc::clone(&release_announce));
    let _release_parent = NotifyOnDrop(Arc::clone(&fixture.release_turn));
    let spawned = manager
        .spawn("terminal-status".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("segment sampling");
    let submission = spawned.submission_id.clone();
    let task_manager = manager.clone();
    let waiting =
        tokio::spawn(async move { task_manager.wait(30_000, &CancellationToken::new()).await });
    let parked_fut = parked.notified();
    tokio::pin!(parked_fut);
    if !parked_fut.as_mut().enable() {
        timeout(Duration::from_secs(3), parked_fut)
            .await
            .expect("wait parked");
    }
    assert_eq!(
        manager.lookup(&spawned.agent_id).expect("lookup").status,
        SubagentStatus::Running
    );
    let announced_fut = announced.notified();
    tokio::pin!(announced_fut);
    assert!(
        !announced_fut.as_mut().enable(),
        "announce hold fired before the segment finished"
    );
    release_child.notify_waiters();
    timeout(Duration::from_secs(3), announced_fut)
        .await
        .expect("announced while status is already stored");
    let waited = timeout(Duration::from_secs(2), waiting)
        .await
        .expect("wait returned while announce hold is held")
        .expect("join")
        .expect("wait");
    assert!(!waited.timed_out && !waited.interrupted, "{waited:?}");
    assert_eq!(waited.updated.len(), 1);
    assert_eq!(waited.updated[0].agent_id, spawned.agent_id);
    assert_eq!(waited.updated[0].status, SubagentStatus::Completed);
    let snap = manager.lookup(&spawned.agent_id).expect("lookup");
    assert_eq!(snap.status, SubagentStatus::Completed);
    assert_eq!(snap.submission_id.as_deref(), Some(submission.as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_wakes_when_notice_arrives_after_recheck() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let _release_parent = NotifyOnDrop(Arc::clone(&fixture.release_turn));
    let spawned = manager
        .spawn("recheck-gap".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let drained = manager.wait(0, &CancellationToken::new()).await.unwrap();
    assert_eq!(drained.updated.len(), 1);
    let gap = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    let _release_gap = NotifyOnDrop(Arc::clone(&gap.release));
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        after_recheck_before_park: Some(gap.clone()),
        ..WaitTestHooks::default()
    }));
    let task_manager = manager.clone();
    let waiting =
        tokio::spawn(async move { task_manager.wait(1_500, &CancellationToken::new()).await });
    timeout(Duration::from_secs(3), async {
        loop {
            if gap.entered_count.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recheck gap");
    append_notice(
        &fixture.handle,
        draft(&spawned.agent_id, "after-recheck", "hidden"),
    )
    .await
    .expect("notice in the recheck gap");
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
    assert!(!caught.timed_out && !caught.interrupted, "{caught:?}");
    assert_eq!(caught.updated.len(), 1);
    assert_eq!(caught.updated[0].agent_id, spawned.agent_id);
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
    let manager = fixture.manager();
    let spawned = manager
        .spawn("shared".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let before = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    let timeout_fire = Arc::new(Notify::new());
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        before_claim: Some(before.clone()),
        timeout_fire: Some(Arc::clone(&timeout_fire)),
        ..WaitTestHooks::default()
    }));
    let left_slot = Arc::new(std::sync::Mutex::new(None));
    let right_slot = Arc::new(std::sync::Mutex::new(None));
    let left_manager = manager.clone();
    let right_manager = manager.clone();
    let left_out = Arc::clone(&left_slot);
    let right_out = Arc::clone(&right_slot);
    tokio::spawn(async move {
        let result = left_manager.wait(10_000, &CancellationToken::new()).await;
        *left_out.lock().expect("left") = Some(result);
    });
    tokio::spawn(async move {
        let result = right_manager.wait(10_000, &CancellationToken::new()).await;
        *right_out.lock().expect("right") = Some(result);
    });
    timeout(Duration::from_secs(3), async {
        loop {
            if before
                .entered_count
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 2
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both waiters");
    before.release.notify_waiters();
    timeout(Duration::from_secs(3), async {
        loop {
            let done = left_slot.lock().expect("left").is_some() as usize
                + right_slot.lock().expect("right").is_some() as usize;
            if done == 1 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("one claim");
    timeout_fire.notify_one();
    timeout(Duration::from_secs(3), async {
        loop {
            if left_slot.lock().expect("left").is_some()
                && right_slot.lock().expect("right").is_some()
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("loser");
    let left = left_slot.lock().expect("left").take().unwrap().unwrap();
    let right = right_slot.lock().expect("right").take().unwrap().unwrap();
    let claimed = usize::from(!left.updated.is_empty()) + usize::from(!right.updated.is_empty());
    assert_eq!(claimed, 1);
    let loser = if left.updated.is_empty() {
        &left
    } else {
        &right
    };
    assert!(loser.timed_out && loser.updated.is_empty(), "{loser:?}");
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_notice_persists_without_parent_turn() {
    let long = format!("{}你", "a".repeat(8191));
    assert!(long.len() > 8192);
    let fixture = ParentFixture::boot_with(1, vec![completed(&long)]).await;
    fixture.open_checkpoint().await;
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
    let manager = fixture.manager();
    let persisted = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    manager.set_notice_publish_hold(Some(NoticePublishHold {
        persisted: Arc::clone(&persisted),
        release: Arc::clone(&release),
    }));
    let spawned = manager
        .spawn("long-child".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), persisted.notified())
        .await
        .expect("persisted before wake");
    let early = manager.wait(0, &CancellationToken::new()).await.unwrap();
    assert!(early.updated.is_empty(), "{early:?}");
    release.notify_waiters();
    let woke = notice_rows(&manager).await;
    assert_eq!(woke.updated.len(), 1);
    assert_eq!(woke.updated[0].agent_id, spawned.agent_id);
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
    let notices = parent_notices(&items);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].result_truncated);
    assert!(notices[0].message.len() <= 8192);
    assert!(notices[0]
        .message
        .is_char_boundary(notices[0].message.len()));
    assert!(!notices[0].message.contains('你'));
    assert!(child_text(&fixture).contains(&long));
    let again = append_notice(
        &fixture.handle,
        draft(&spawned.agent_id, &spawned.submission_id, "duplicate"),
    )
    .await
    .unwrap();
    assert_eq!(again.notice_seq, notices[0].notice_seq);
    assert_eq!(
        parent_notices(&fixture.handle.items().await.unwrap()).len(),
        1
    );
    assert!(manager.lookup(&spawned.agent_id).unwrap().resident);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_notice_preserves_queued_results() {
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
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("pair".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("a running");
    let queued_id = manager
        .send_message(
            &spawned.agent_id,
            "task-b".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue b");
    running_release.notify_waiters();
    timeout(Duration::from_secs(3), queued_started.notified())
        .await
        .expect("b running");
    let notices = parent_notices(&fixture.handle.items().await.unwrap());
    assert!(notices.iter().any(|notice| {
        notice.submission_id == spawned.submission_id
            && notice.status == SubagentNoticeStatus::Completed
            && notice.message == "answer-a"
    }));
    let waited = notice_rows(&manager).await;
    assert!(waited
        .updated
        .iter()
        .any(|row| { row.agent_id == spawned.agent_id && row.status == SubagentStatus::Running }));
    assert_eq!(
        manager
            .lookup(&spawned.agent_id)
            .unwrap()
            .submission_id
            .as_deref(),
        Some(queued_id.as_str())
    );
    queued_release.notify_waiters();
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let retry = append_notice(
        &fixture.handle,
        draft(&spawned.agent_id, &spawned.submission_id, "retry"),
    )
    .await
    .unwrap();
    let notices = parent_notices(&fixture.handle.items().await.unwrap());
    assert_eq!(
        notices
            .iter()
            .filter(|notice| notice.submission_id == spawned.submission_id)
            .count(),
        1
    );
    assert_eq!(
        retry.notice_seq,
        notices
            .iter()
            .find(|notice| notice.submission_id == spawned.submission_id)
            .unwrap()
            .notice_seq
    );
    assert!(manager.lookup(&spawned.agent_id).unwrap().resident);
    fixture.release_turn.notify_waiters();
}

async fn compact_session(
    dir: &std::path::Path,
    name: &str,
    scripts: Vec<ScriptedResponse>,
    window: u64,
) -> (shell::SessionHandle, ScriptedProbe) {
    let cwd = dir.to_path_buf();
    let chat = chat::ChatStateHandle::spawn(cwd.join(name), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle_with_limits(scripts, window, 1_024);
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        protocol::ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ));
    let handle = AgentHost::new_session_with_handles(
        cwd,
        agent_definition(agent::PermissionMode::Default),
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
async fn subagent_notice_survives_compact() {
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
    let early = append_notice(&handle, draft("agent-1", "sub-early", "early-notice-body"))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::user("later-user"))
        .await
        .unwrap();
    append_notice(&handle, draft("agent-1", "sub-tail", "tail-notice-body"))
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
    let notices = parent_notices(&items);
    assert!(!notices
        .iter()
        .any(|notice| notice.message == "early-notice-body"));
    assert_eq!(
        notices
            .iter()
            .filter(|notice| notice.message == "tail-notice-body")
            .count(),
        1
    );
    let captured = format!("{:?}", probe.captured_requests());
    assert_eq!(captured.matches("early-notice-body").count(), 1);
    assert!(!captured.contains("tail-notice-body"));
    assert!(items.iter().any(|item| matches!(item, ConversationItem::SessionMeta(meta) if meta.title.as_deref() == Some("kept-title"))));
    assert!(items.iter().any(
        |item| matches!(item, ConversationItem::Route(route) if route.provider == "kept-provider")
    ));
    let replay = append_notice(&handle, draft("agent-1", "sub-early", "ignored"))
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
async fn subagent_notice_enters_summary_when_working_tail_exceeds_budget() {
    const MARKER: &str = "CHILD_RESULT_MUST_SURVIVE_COMPACT";
    // The smaller window also forces fitted summarizer input; the notice must
    // survive that fit even though the surrounding assistant history cannot.
    for window in [256_000, 12_000] {
        let dir = tempfile::tempdir().unwrap();
        let summary = format!("<summary>\n{MARKER}\n{}\n</summary>", "y".repeat(520));
        let (handle, probe) = compact_session(
            dir.path(),
            "long-tail.jsonl",
            vec![completed(&summary), completed("next-parent")],
            window,
        )
        .await;
        seed_compact_history(&handle).await;
        append_notice(&handle, draft("agent-1", "over-budget-tail", MARKER))
            .await
            .unwrap();
        // This final item alone uses 16,001 local tokens, exceeding the 16,000
        // working-tail budget and evicting the earlier notice from the raw tail.
        handle
            .push_item(ConversationItem::assistant("x".repeat(64_001), Vec::new()))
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
        let compact_requests = probe.captured_requests();
        assert!(
            format!("{:?}", compact_requests[0].items).contains(MARKER),
            "a notice removed from the working tail must reach the summarizer"
        );
        let items = handle.items().await.unwrap();
        assert!(!parent_notices(&items)
            .iter()
            .any(|notice| notice.message == MARKER));
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(reminder) if reminder.content.contains(MARKER)
        )));
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: "after-long-tail-compact".into(),
            text: "continue".into(),
            image_spans: Vec::new(),
            route: shell::FollowUpRoute::Queue,
            respond_to: tx,
        });
        timeout(Duration::from_secs(3), rx)
            .await
            .expect("next")
            .unwrap();
        let requests = probe.captured_requests();
        assert!(format!("{:?}", requests.last().unwrap().items).contains(MARKER));
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_notice_enters_summary_when_final_fit_drops_it() {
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
    append_notice(&handle, draft("agent-1", "final-fit-tail", MARKER))
        .await
        .unwrap();
    // The notice and this assistant fit the 16,000-token working tail. The
    // first summary and the request envelope then push that tail over the window.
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
    assert_eq!(requests.len(), 2, "a lost notice requires a fresh summary");
    assert!(!format!("{:?}", requests[0].items).contains(MARKER));
    assert!(format!("{:?}", requests[1].items).contains(MARKER));
    let items = handle.items().await.unwrap();
    assert!(!parent_notices(&items)
        .iter()
        .any(|notice| notice.message == MARKER));
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder) if reminder.content.contains(MARKER)
    )));
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_notice_survives_compact_when_summary_input_cannot_fit() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, probe) = compact_session(
        dir.path(),
        "notice-input-too-large.jsonl",
        vec![ScriptedResponse::Events(vec![summary_event()])],
        4_000,
    )
    .await;
    seed_compact_history(&handle).await;
    let body = "n".repeat(8 * 1024);
    let receipt = append_notice(&handle, draft("agent-1", "large-summary-input", &body))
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
        .expect_err("compaction must fail rather than omit an unsummarized notice");
    assert!(
        error.to_ascii_lowercase().contains("context window"),
        "{error}"
    );
    let after = handle.items().await.unwrap();
    assert_eq!(after, original);
    assert!(parent_notices(&after)
        .iter()
        .any(|notice| notice.notice_seq == receipt.notice_seq && notice.message == body));
    assert!(probe.captured_requests().is_empty());
    handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_notice_survives_compact_race() {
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
    let kept = append_notice(&handle, draft("agent-1", "during", "during-notice"))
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
        parent_notices(&items)
            .iter()
            .filter(|notice| notice.notice_seq == kept.notice_seq)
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
    let kept = append_notice(&handle, draft("agent-1", "race", "race-notice"))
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
    assert!(parent_notices(&handle.items().await.unwrap())
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));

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
    let kept = append_notice(&handle, draft("agent-1", "huge", &huge))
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
    assert!(parent_notices(&handle.items().await.unwrap())
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));

    let dir = tempfile::tempdir().unwrap();
    let (handle, _) = compact_session(
        dir.path(),
        "fault.jsonl",
        vec![ScriptedResponse::Events(vec![summary_event()])],
        256_000,
    )
    .await;
    seed_compact_history(&handle).await;
    let kept = append_notice(&handle, draft("agent-1", "fault", "fault-notice"))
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
    assert!(parent_notices(&handle.items().await.unwrap())
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));
    let _ = PathBuf::new();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_followup_accept_lets_spawn_commit() {
    let fixture = ParentFixture::boot_with_scripts(
        2,
        vec![
            vec![completed("first"), completed("follow")],
            vec![completed("second")],
        ],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("first".into(), &CancellationToken::new())
        .await
        .expect("first");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    fixture.finish_turn().await;
    fixture.open_checkpoint().await;
    let pause = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    manager.set_spawn_test_gate(Some(pause.clone()));
    let manager_b = manager.clone();
    let task_b = tokio::spawn(async move {
        manager_b
            .spawn("second".into(), &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("spawn b parked");
    let (hold, reached, release, sent) = accept_hold();
    manager.set_resident_accept_send_hold(&spawned.agent_id, Some(hold));
    let task_manager = manager.clone();
    let agent_id = spawned.agent_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .send_message(
                &agent_id,
                "accepted-follow-up".into(),
                SubagentDelivery::Steer,
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("follow-up held");
    release.notify_waiters();
    timeout(Duration::from_secs(3), sent.notified())
        .await
        .expect("follow-up accepted");
    let follow = timeout(Duration::from_secs(3), task)
        .await
        .expect("follow-up join")
        .expect("task")
        .expect("accepted");
    assert!(!follow.is_empty());
    pause.release.notify_waiters();
    let second = timeout(Duration::from_secs(3), task_b)
        .await
        .expect("spawn b")
        .expect("join")
        .expect("accepted follow-up must not cancel the parked spawn");
    assert_ne!(second.agent_id, spawned.agent_id);
    fixture.release_turn.notify_waiters();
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
    let manager = fixture.manager();
    let spawned = manager
        .spawn("initial".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let (hold, reached, release, sent) = accept_hold();
    manager.set_resident_accept_send_hold(&spawned.agent_id, Some(hold));
    let left_manager = manager.clone();
    let right_manager = manager.clone();
    let left_id = spawned.agent_id.clone();
    let right_id = spawned.agent_id.clone();
    let left = tokio::spawn(async move {
        left_manager
            .send_message(
                &left_id,
                "left-body".into(),
                SubagentDelivery::Queue,
                &CancellationToken::new(),
            )
            .await
    });
    let right = tokio::spawn(async move {
        right_manager
            .send_message(
                &right_id,
                "right-body".into(),
                SubagentDelivery::Queue,
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("first accept held");
    release.notify_waiters();
    timeout(Duration::from_secs(3), sent.notified())
        .await
        .expect("first accept sent");
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .expect("second accept held");
    release.notify_waiters();
    let left_id = timeout(Duration::from_secs(3), left)
        .await
        .expect("left join")
        .expect("task")
        .expect("left");
    let right_id = timeout(Duration::from_secs(3), right)
        .await
        .expect("right join")
        .expect("task")
        .expect("right");
    assert_ne!(left_id, right_id);
    let notices = timeout(Duration::from_secs(3), async {
        loop {
            let notices = parent_notices(&fixture.handle.items().await.unwrap_or_default());
            let has_left = notices.iter().any(|notice| notice.submission_id == left_id);
            let has_right = notices
                .iter()
                .any(|notice| notice.submission_id == right_id);
            if has_left && has_right {
                return notices;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both queued prompt ids");
    let text = child_text(&fixture);
    assert!(text.contains("left-body"), "{text}");
    assert!(text.contains("right-body"), "{text}");
    let _ = notices;
    assert!(manager.lookup(&spawned.agent_id).expect("one").resident);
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
    let manager = fixture.manager();
    let spawned = manager
        .spawn("initial".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    manager.close_all().await.expect("unload");
    assert!(!manager.lookup(&spawned.agent_id).expect("disk").resident);
    let pause = SpawnTestGate::new(SpawnPause::AfterActorCreated);
    manager.set_spawn_test_gate(Some(pause.clone()));
    let left_manager = manager.clone();
    let right_manager = manager.clone();
    let left_id = spawned.agent_id.clone();
    let right_id = spawned.agent_id.clone();
    let left = tokio::spawn(async move {
        left_manager
            .send_message(
                &left_id,
                "reload-left".into(),
                SubagentDelivery::Queue,
                &CancellationToken::new(),
            )
            .await
    });
    let right = tokio::spawn(async move {
        right_manager
            .send_message(
                &right_id,
                "reload-right".into(),
                SubagentDelivery::Queue,
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("reload parked");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        pause
            .entered_count
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(fixture.observed.lock().expect("observed").len(), 2);
    pause.release.notify_waiters();
    let left_submission = timeout(Duration::from_secs(3), left)
        .await
        .expect("left join")
        .expect("task")
        .expect("left reload");
    let right_submission = timeout(Duration::from_secs(3), right)
        .await
        .expect("right join")
        .expect("task")
        .expect("right submit");
    assert_ne!(left_submission, right_submission);
    assert_eq!(fixture.observed.lock().expect("observed").len(), 2);
    let snap = manager.lookup(&spawned.agent_id).expect("resident");
    assert!(snap.resident);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_aborted_reload_shuts_the_child_down() {
    let fixture = ParentFixture::boot_with_scripts(1, vec![vec![completed("first")]]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("initial".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    manager.close_all().await.expect("unload");
    let pause = SpawnTestGate::new(SpawnPause::AfterActorCreated);
    manager.set_spawn_test_gate(Some(pause.clone()));
    let task_manager = manager.clone();
    let agent_id = spawned.agent_id.clone();
    let task = tokio::spawn(async move {
        task_manager
            .send_message(
                &agent_id,
                "reload-me".into(),
                SubagentDelivery::Queue,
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
    wait_until(|| probe.exited()).await;
    wait_until(|| manager.live_supervisors() == 0).await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_shutdown_waits_for_paused_reload_cleanup() {
    let fixture = ParentFixture::boot_with_scripts(1, vec![vec![completed("first")]]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("initial".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    manager.close_all().await.expect("unload");
    let pause = SpawnTestGate::new(SpawnPause::AfterActorCreated);
    manager.set_spawn_test_gate(Some(pause.clone()));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *fixture.next_shutdown_hold.lock().expect("hold") = Some(shell::session::ShutdownTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        fail_with: None,
    });
    let task_manager = manager.clone();
    let agent_id = spawned.agent_id.clone();
    let _reload = tokio::spawn(async move {
        task_manager
            .send_message(
                &agent_id,
                "reload-me".into(),
                SubagentDelivery::Queue,
                &CancellationToken::new(),
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("reload parked");
    let probe = fixture.observed.lock().expect("observed")[1].probe.clone();
    assert!(!probe.exited());
    let shutdown_manager = manager.clone();
    let mut shutdown_task = tokio::spawn(async move { shutdown_manager.shutdown().await });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("child shutdown held");
    tokio::select! {
        biased;
        result = &mut shutdown_task => panic!("shutdown returned while the actor was still up: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    assert!(
        !probe.exited(),
        "actor exited before shutdown finished cleanup"
    );
    release.notify_waiters();
    timeout(Duration::from_secs(3), shutdown_task)
        .await
        .expect("shutdown")
        .expect("join")
        .expect("cleanup finished");
    wait_until(|| probe.exited()).await;
    assert_eq!(manager.live_supervisors(), 0);
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_shutdown_keeps_finished_agent_reloadable() {
    let fixture = ParentFixture::boot_with(1, vec![completed("finished-body")]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let persisted = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    manager.set_notice_publish_hold(Some(NoticePublishHold {
        persisted: Arc::clone(&persisted),
        release: Arc::clone(&release),
    }));
    let spawned = manager
        .spawn("finish-then-stop".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), persisted.notified())
        .await
        .expect("notice persisted before status");
    let manager_stop = manager.clone();
    let shutdown_task = tokio::spawn(async move { manager_stop.shutdown().await });
    tokio::task::yield_now().await;
    release.notify_waiters();
    timeout(Duration::from_secs(3), shutdown_task)
        .await
        .expect("shutdown join")
        .expect("task")
        .expect("shutdown");
    let snap = manager.lookup(&spawned.agent_id).expect("record");
    assert_eq!(snap.status, SubagentStatus::Completed);
    assert!(snap.reloadable, "{snap:?}");
    assert!(!snap.resident);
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
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let spawned = manager
        .spawn("late-steer".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), running_started.notified())
        .await
        .expect("child sampling");
    let pause_at = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    manager.set_resident_inject_pause(
        &spawned.agent_id,
        Some(InjectTestPause {
            after_lease: None,
            after_persist: None,
            after_empty_lease: Some(Arc::clone(&pause_at)),
            after_usage: None,
            resume: Arc::clone(&resume),
        }),
    );
    running_release.notify_waiters();
    timeout(Duration::from_secs(3), pause_at.notified())
        .await
        .expect("final empty lease");
    let late = manager
        .send_message(
            &spawned.agent_id,
            "after-window".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("late steer");
    assert_ne!(late, spawned.submission_id);
    manager.set_resident_inject_pause(&spawned.agent_id, None);
    resume.notify_waiters();
    wait_status(&manager, &spawned.agent_id, SubagentStatus::Completed).await;
    let notices = parent_notices(&fixture.handle.items().await.unwrap());
    assert!(notices.iter().any(|notice| {
        notice.submission_id == spawned.submission_id && notice.message == "first-answer"
    }));
    assert!(notices
        .iter()
        .any(|notice| notice.submission_id == late && notice.message == "follow-answer"));
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_delayed_notice_keeps_the_newer_segment_running() {
    let a_start = Arc::new(Notify::new());
    let a_release = Arc::new(Notify::new());
    let c_start = Arc::new(Notify::new());
    let c_release = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        1,
        vec![
            gated(a_start.clone(), a_release.clone(), "a"),
            completed("b"),
            gated(c_start.clone(), c_release.clone(), "c"),
        ],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let child = manager
        .spawn("a".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    timeout(Duration::from_secs(3), a_start.notified())
        .await
        .expect("a started");
    let hold_a = NoticePublishHold {
        persisted: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    manager.set_notice_publish_hold(Some(hold_a.clone()));
    manager
        .send_message(
            &child.agent_id,
            "b".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue b");
    let c_id = manager
        .send_message(
            &child.agent_id,
            "c".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue c");
    let reached_a = hold_a.persisted.notified();
    tokio::pin!(reached_a);
    reached_a.as_mut().enable();
    a_release.notify_one();
    timeout(Duration::from_secs(3), &mut reached_a)
        .await
        .expect("a persisted");
    timeout(Duration::from_secs(3), c_start.notified())
        .await
        .expect("c started");
    let hold_b = NoticePublishHold {
        persisted: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    manager.set_notice_publish_hold(Some(hold_b.clone()));
    let reached_b = hold_b.persisted.notified();
    tokio::pin!(reached_b);
    reached_b.as_mut().enable();
    hold_a.release.notify_one();
    timeout(Duration::from_secs(3), &mut reached_b)
        .await
        .expect("b persisted");
    let announced = NoticeAnnounceHold {
        announced: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    manager.set_notice_announce_hold(Some(announced.clone()));
    let reached_announce = announced.announced.notified();
    tokio::pin!(reached_announce);
    reached_announce.as_mut().enable();
    hold_b.release.notify_one();
    timeout(Duration::from_secs(3), &mut reached_announce)
        .await
        .expect("b announced");
    let snapshot = manager.lookup(&child.agent_id).expect("lookup");
    let listed = manager.list().await.expect("list");
    let waited = manager
        .wait(0, &CancellationToken::new())
        .await
        .expect("wait");
    assert_eq!(snapshot.status, SubagentStatus::Running);
    assert_eq!(snapshot.submission_id.as_deref(), Some(c_id.as_str()));
    let row = listed
        .agents
        .iter()
        .find(|row| row.agent_id == child.agent_id)
        .expect("listed");
    assert_eq!(row.status, SubagentStatus::Running);
    assert_eq!(row.submission_id.as_deref(), Some(c_id.as_str()));
    assert!(waited.updated.iter().any(|update| {
        update.agent_id == child.agent_id && update.status == SubagentStatus::Running
    }));
    assert!(waited
        .updated
        .iter()
        .filter(|update| update.agent_id == child.agent_id)
        .all(|update| update.status == SubagentStatus::Running));
    announced.release.notify_one();
    c_release.notify_one();
    manager.set_notice_publish_hold(None);
    manager.set_notice_announce_hold(None);
    let _ = manager.close_all().await;
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_delete_collects_a_running_child() {
    let fixture = ParentFixture::boot_with(1, vec![ScriptedResponse::HangUntilCancel]).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let _child = manager
        .spawn("run".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    let result = timeout(Duration::from_secs(5), fixture.handle.delete()).await;
    assert!(
        matches!(result, Ok(Ok(()))),
        "delete must finish while the child can still publish its notice: {result:?}"
    );
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_wait_does_not_restart_its_deadline() {
    let fixture = ParentFixture::boot().await;
    let manager = fixture.manager();
    let gate = SpawnTestGate::new(SpawnPause::BeforeTaint);
    manager.set_wait_test_hooks(Some(WaitTestHooks {
        after_recheck_before_park: Some(gate.clone()),
        ..WaitTestHooks::default()
    }));
    let reached = gate.entered.notified();
    tokio::pin!(reached);
    reached.as_mut().enable();
    let waiter = {
        let manager = manager.clone();
        tokio::spawn(async move {
            let begin = std::time::Instant::now();
            let result = manager.wait(100, &CancellationToken::new()).await;
            (begin.elapsed(), result)
        })
    };
    timeout(Duration::from_secs(3), &mut reached)
        .await
        .expect("parked");
    manager.set_wait_test_hooks(None);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (tx, rx) = oneshot::channel();
    fixture.handle.send(SessionCommand::AppendSubagentNotice {
        notice: SubagentNoticeDraft {
            agent_id: "abc".into(),
            submission_id: "input".into(),
            status: SubagentNoticeStatus::Completed,
            message: "done".into(),
            result_truncated: false,
        }
        .into(),
        before_announce: None,
        respond_to: tx,
    });
    rx.await.expect("append").expect("notice");
    let consumed = manager
        .wait(0, &CancellationToken::new())
        .await
        .expect("claim");
    assert_eq!(consumed.updated.len(), 1);
    gate.release.notify_waiters();
    let (elapsed, result) = timeout(Duration::from_secs(1), waiter)
        .await
        .expect("waiter")
        .expect("join");
    let result = result.expect("wait");
    assert!(result.timed_out, "{result:?}");
    assert!(
        elapsed < Duration::from_millis(150),
        "a notice claimed by another waiter restarted the deadline: {elapsed:?}"
    );
    fixture.release_turn.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_cancelled_reload_becomes_a_tombstone() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let child = manager
        .spawn("first".into(), &CancellationToken::new())
        .await
        .expect("spawn");
    wait_status(&manager, &child.agent_id, SubagentStatus::Completed).await;
    manager.close_all().await.expect("unload");
    let _ = fixture.factory.clone().with_sampler_factory(|_| {
        let (handle, _) =
            scripted_handle_with_limits(vec![ScriptedResponse::HangUntilCancel], 1_000_000, 8192);
        handle
    });
    let after_accept = Arc::new(Notify::new());
    let start_release = Arc::new(Notify::new());
    let (mut hold, reached, release, _) = accept_hold();
    hold.after_sent = Some(shell::session::SubagentTaintTestHold {
        started: after_accept.clone(),
        release: start_release.clone(),
    });
    *fixture.child_accept_send_hold.lock().unwrap() = Some(hold);
    let gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    manager.set_spawn_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let waiter = {
        let manager = manager.clone();
        let id = child.agent_id.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            manager
                .send_message(
                    &id,
                    "accepted-reload".into(),
                    SubagentDelivery::Queue,
                    &cancel,
                )
                .await
        })
    };
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .unwrap();
    release.notify_waiters();
    timeout(Duration::from_secs(3), after_accept.notified())
        .await
        .unwrap();
    timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .expect("accepted");
    let accepted_snapshot = manager.lookup(&child.agent_id).unwrap();
    let pending_at_accept = accepted_snapshot.status;
    let path = accepted_snapshot.session_path.unwrap();
    let durable_at_accept = std::fs::read_to_string(path)
        .unwrap()
        .contains("accepted-reload");
    cancel.cancel();
    start_release.notify_waiters();
    let result = timeout(Duration::from_secs(3), waiter)
        .await
        .expect("reload finished")
        .expect("join");
    assert_eq!(result.expect_err("cancelled"), SubagentError::Cancelled);
    let snapshot = manager.lookup(&child.agent_id).expect("lookup");
    let path = snapshot.session_path.clone().expect("session path");
    let transcript = std::fs::read_to_string(path).expect("transcript");
    assert_eq!(pending_at_accept, SubagentStatus::Pending);
    assert!(
        durable_at_accept,
        "accept acknowledged before the input was durable"
    );
    assert_eq!(transcript.matches("accepted-reload").count(), 1);
    assert_eq!(snapshot.status, SubagentStatus::Cancelled);
    assert!(!snapshot.reloadable);
    assert!(!snapshot.resident);
    let notices = parent_notices(&fixture.handle.items().await.unwrap());
    assert!(notices.iter().any(|notice| {
        notice.agent_id == child.agent_id
            && notice.submission_id == snapshot.submission_id.clone().unwrap_or_default()
            && notice.status == SubagentNoticeStatus::Cancelled
            && notice.message == CANCELLED_BODY
    }));
    manager.set_spawn_test_gate(None);
    let _ = manager.shutdown().await;
    fixture.release_turn.notify_waiters();
}

struct SnapshotResolver(shell::ChildSessionConfig);
#[async_trait::async_trait]
impl shell::ChildConfigResolver for SnapshotResolver {
    async fn resolve(
        &self,
        _saved: &shell::PersistedChildConfig,
    ) -> Result<shell::ChildSessionConfig, shell::ReloadConfigError> {
        Ok(self.0.clone())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_case_alias_cannot_create_a_second_actor() {
    let mut fixture = ParentFixture::boot_with(1, vec![ScriptedResponse::HangUntilCancel]).await;
    fixture.open_checkpoint().await;
    let (tx, rx) = oneshot::channel();
    fixture
        .handle
        .send(SessionCommand::SnapshotForSubagent { respond_to: tx });
    fixture.resolver = Arc::new(SnapshotResolver(rx.await.unwrap().unwrap()));
    let manager = fixture.manager();
    let child = manager
        .spawn("original".into(), &CancellationToken::new())
        .await
        .unwrap();
    let alias = child.agent_id.to_ascii_uppercase();
    assert_ne!(alias, child.agent_id);
    let alias_path = fixture.store_dir.join(format!("{alias}.meta.json"));
    if !alias_path.exists() {
        // Exercise the same record/path identity mismatch on case-sensitive filesystems.
        std::fs::copy(
            fixture
                .store_dir
                .join(format!("{}.meta.json", child.agent_id)),
            &alias_path,
        )
        .unwrap();
    }
    let result = manager
        .send_message(
            &alias,
            "alias must not run".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await;
    let actors = fixture.factory.create_count();
    manager.shutdown().await.unwrap();
    fixture.release_turn.notify_waiters();
    assert_eq!(result, Err(SubagentError::NotFound));
    assert_eq!(actors, 1, "case-changed ID created a second actor");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_rejected_reload_preserves_the_last_submission() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let child = manager
        .spawn("first".into(), &CancellationToken::new())
        .await
        .unwrap();
    wait_status(&manager, &child.agent_id, SubagentStatus::Completed).await;
    manager.close_all().await.unwrap();
    let original = manager.lookup(&child.agent_id).unwrap();
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let sent = Arc::new(Notify::new());
    *fixture.child_accept_send_hold.lock().unwrap() = Some(SubagentAcceptSendHold {
        after_sent: None,
        reached: reached.clone(),
        release: release.clone(),
        sent: sent.clone(),
    });
    let window = SpawnTestGate::new(SpawnPause::CancelledAcceptAfterClose);
    manager.set_spawn_test_gate(Some(window.clone()));
    let cancel = CancellationToken::new();
    let task = {
        let manager = manager.clone();
        let id = child.agent_id.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            manager
                .send_message(
                    &id,
                    "never-accepted".into(),
                    SubagentDelivery::Queue,
                    &cancel,
                )
                .await
        })
    };
    timeout(Duration::from_secs(3), reached.notified())
        .await
        .unwrap();
    cancel.cancel();
    timeout(Duration::from_secs(3), window.entered.notified())
        .await
        .unwrap();
    release.notify_waiters();
    timeout(Duration::from_secs(3), sent.notified())
        .await
        .unwrap();
    window.release.notify_waiters();
    let result = timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, Err(SubagentError::Cancelled));
    let after = manager.lookup(&child.agent_id).unwrap();
    let transcript = std::fs::read_to_string(after.session_path.clone().unwrap()).unwrap();
    assert!(!transcript.contains("never-accepted"));
    assert_eq!(after.status, SubagentStatus::Completed);
    assert!(after.reloadable);
    manager.set_spawn_test_gate(None);
    manager.shutdown().await.unwrap();
    fixture.release_turn.notify_waiters();
    assert_eq!(
        after.submission_id, original.submission_id,
        "rejected input changed the id of the previous Completed segment"
    );
}
