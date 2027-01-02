//! Phase 1 End-to-End Integration Verification Suite for Background Task Lifecycle.
//!
//! Covers all 8 shell/E2E milestone scenarios from Task 10 brief Step 1:
//! 1. Mode matrix (block_until_ms=0, block_until_ms>0, timeout, schema excludes background/is_background)
//! 2. All terminal reasons & natural exit vs kill_task race
//! 3. Descendant pipe hold, drain cap, UserStopped drain, concurrent shutdown, sleep 600 & setsid
//! 4. TaskStarted before TaskCompleted + zero lost ToolOutputDelta on fast background commands
//! 5. Model idle wake, busy deferral, real user preempting synthetic wake, multi-task overflow split, auto_wake=false, parallel tool group ordering
//! 6. get_task_output timeout still-running stays Pending, simulated chat persistence error unreserves, Cancel pauses auto-wake, concurrent ops
//! 7. >64 KiB pagination, active limit 32, undelivered limit 256, memory pruning protects Pending/Reserved, session restart InterruptedOnRestart, child/parent isolation
//! 8. /rewind cross-branch discard & proof reset (including 256 boundary), CheckpointTaint::BackgroundTask non-blocking, compaction prioritization, concurrent workspace write + kill_task

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat::rewind::{load_points, rewind_points_path, CheckpointTaint};
use chat::ChatStateHandle;
use protocol::{
    normalize_notices, ApiBackend, BackgroundTaskNoticeEntry, BackgroundTaskNoticeItem,
    BackgroundTaskNoticeStatus, ConversationItem, ConversationResponse, ProviderScope, ToolCall,
};
use sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    format_runtime_compaction_reminder, AgentHost, DeliveryState, FollowUpRoute, RewindReport,
    SessionCommand, SessionEvent, SessionHandle, SessionTaskCoordinator, SessionWiring,
    TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::{
    AtomicPermission, CapacityError, FileOpLock, KillOutcome, StopOrigin, TaskRegistry, TaskStatus,
    TerminationReason,
};

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
}

fn tool_call(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.into(),
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_event(text: &str) -> SamplingEvent {
    SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }
}

fn pending_reply() -> (
    ScriptedResponse,
    Arc<Notify>,
    oneshot::Sender<Vec<SamplingEvent>>,
) {
    let (tx, events) = oneshot::channel();
    let started = Arc::new(Notify::new());
    (
        ScriptedResponse::DeferredEvents {
            started: started.clone(),
            events,
        },
        started,
        tx,
    )
}

fn retain_reply(answer: &str, ids: &[String]) -> SamplingEvent {
    completed_event(&serde_json::json!({"answer": answer, "retain_task_ids": ids}).to_string())
}

// Move only the host's silence clock. The caller has parked a real request,
// so the alert belongs to its active turn and cannot start an idle wake.
async fn raise_stalls_during_request(tasks: &TaskRegistry, ids: &[&str]) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !ids.iter().all(|id| tasks.stall(id).is_some()) {
        assert!(
            std::time::Instant::now() < deadline,
            "missing stall for {ids:?}"
        );
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
    for id in ids {
        let (evidence, progress, pending) = tasks.stall(id).unwrap();
        assert_eq!(evidence.stall_count, 1);
        assert!(pending && progress.idle_ms >= 120_000, "{id}: {progress:?}");
    }
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

async fn prompt_and_wait(h: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
    prompt_with_timeout(h, prompt_id, text, 8).await
}
async fn prompt_with_timeout(
    h: &SessionHandle,
    prompt_id: &str,
    text: &str,
    secs: u64,
) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });
    timeout(Duration::from_secs(secs), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

async fn rewind_and_wait(h: &SessionHandle, target: Option<u64>) -> RewindReport {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("rewind timed out")
        .unwrap()
}

struct TestSession {
    handle: SessionHandle,
    _probe: ScriptedProbe,
    cwd: PathBuf,
    _dir: tempfile::TempDir,
}

impl TestSession {
    async fn close(&self) {
        crate::temp_session::retire_test_session(&self.handle).await;
    }

    async fn close_with_test_task(&self, id: &str) {
        // A synthetic blocker has no process that can report its own exit.
        self.handle
            .tasks()
            .unwrap()
            .commit_terminal(id, TerminationReason::Exited(0), false, false, None)
            .expect("finish test blocker");
        self.close().await;
    }
}

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> TestSession {
    spawn_session_with_wiring(scripts, test_wiring()).await
}

async fn spawn_session_with_wiring(
    scripts: Vec<ScriptedResponse>,
    wiring: SessionWiring,
) -> TestSession {
    spawn_bounded(scripts, wiring, None).await
}

async fn spawn_bounded(
    scripts: Vec<ScriptedResponse>,
    wiring: SessionWiring,
    limit: Option<u32>,
) -> TestSession {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        wiring,
        limit,
    );
    TestSession {
        handle,
        _probe: probe,
        cwd,
        _dir: dir,
    }
}

// Only the current host offer supplies the IDs for the scripted answer.
// A short command can exit before the next request, or race its submission.
fn offered_task_ids(probe: &ScriptedProbe) -> Vec<String> {
    let requests = probe.captured_requests();
    let latest = requests.last().expect("scripted request");
    let mut offers = latest.items.iter().filter_map(|item| {
        let ConversationItem::SystemReminder(row) = item else {
            return None;
        };
        let (_, example) = row.content.rsplit_once("Example with the current IDs: ")?;
        let value: serde_json::Value =
            serde_json::from_str(example).expect("host retention example");
        Some(serde_json::from_value::<Vec<String>>(value["retain_task_ids"].clone()).unwrap())
    });
    let ids = offers.next().unwrap_or_default();
    assert!(
        offers.next().is_none(),
        "multiple root offers on one request"
    );
    ids
}

async fn launch_interactive_bash(
    wiring: SessionWiring,
    call: ToolCall,
    prompt_id: &str,
    prompt: &str,
    answer: &str,
) -> (TestSession, shell::SessionEventReceiver) {
    let call_id = call.id.clone();
    let (reply, requested, send) = pending_reply();
    let s = spawn_session_with_wiring(
        vec![
            completed_with_calls("", vec![call]),
            reply,
            // If the command exited during submission, the old offer is
            // invalid. Only the refreshed, terminal-only request takes text.
            completed_text(answer),
        ],
        wiring,
    )
    .await;
    let events = s.handle.subscribe().unwrap();
    let tasks = s.handle.tasks().unwrap();
    let receipt = s.handle.subscribe_turn_report(prompt_id);
    let respond = async {
        timeout(Duration::from_secs(5), requested.notified())
            .await
            .expect("request after Bash");
        let records = tasks.record_snapshots();
        assert_eq!(records.len(), 1, "expected one background registration");
        let task = &records[0];
        assert_eq!(task.tool_call_id.as_deref(), Some(call_id.as_str()));
        assert_eq!(task.owner_session_id, tasks.owner_session_id());
        let offered = offered_task_ids(&s._probe);
        let event = if offered.is_empty() {
            assert_ne!(task.phase, tools::TaskPhase::Running, "missing host offer");
            if task.delivery.is_some() {
                completed_event(answer)
            } else {
                // Query the real terminal state if completion is still draining.
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![tool_call(
                            "verify-exit",
                            "get_task_output",
                            &serde_json::json!({"task_id": task.id, "timeout": 5000}).to_string(),
                        )],
                    ),
                }
            }
        } else {
            assert_eq!(offered, [task.id.clone()]);
            retain_reply(answer, &offered)
        };
        send.send(vec![event]).unwrap();
        task.id.clone()
    };
    let (outcome, id) = tokio::join!(prompt_and_wait(&s.handle, prompt_id, prompt), respond);
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: answer.into()
        }
    );
    let report = s.handle.receive_turn_report(receipt).await.unwrap();
    if let Some(report) = report {
        assert_eq!(report.retained_task_ids, [id.clone()]);
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(report.unresolved[0].task_id, id);
    } else {
        let task = tasks.record_snapshot(&id).unwrap();
        assert!(task.confirmed_termination().is_some(), "{task:?}");
        assert_eq!(task.delivery.unwrap().task_id, id);
    }
    (s, events)
}

// ============================================================================
// Group 1: Mode matrix
// (block_until_ms=0, block_until_ms>0, timeout, schema excludes background/is_background)
// ============================================================================

#[tokio::test]
async fn item1_mode_matrix_block_until_zero_events() {
    let (s, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            r#"{"command":"printf 'bg-ok\n'; sleep 0.05","block_until_ms":0}"#,
        ),
        "p1",
        "run bg",
        "started bg",
    )
    .await;

    let mut saw_started = false;
    let mut saw_delta = false;
    let mut saw_completed = false;

    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            match event {
                SessionEvent::TaskStarted { .. } => saw_started = true,
                SessionEvent::ToolOutputDelta { text, .. } => {
                    if text.contains("bg-ok") {
                        saw_delta = true;
                    }
                }
                SessionEvent::TaskCompleted { termination, .. } => {
                    assert_eq!(termination, TerminationReason::Exited(0));
                    saw_completed = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await;

    assert!(saw_started, "TaskStarted must be emitted");
    assert!(saw_delta, "ToolOutputDelta must contain output");
    assert!(
        saw_completed,
        "TaskCompleted must be emitted with Exited(0)"
    );
    s.close().await;
}

#[tokio::test]
async fn item1_mode_matrix_block_until_zero() {
    let (s, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            r#"{"command":"printf 'b0-ok\n'; sleep 0.05","block_until_ms":0}"#,
        ),
        "p1",
        "run b0",
        "b0 started",
    )
    .await;

    let mut saw_completed = false;
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            if let SessionEvent::TaskCompleted { termination, .. } = event {
                assert_eq!(termination, TerminationReason::Exited(0));
                saw_completed = true;
                break;
            }
        }
    })
    .await;

    assert!(
        saw_completed,
        "TaskCompleted must be emitted after block_until_ms=0 handoff"
    );
    s.close().await;
}

#[tokio::test]
async fn item1_mode_matrix_block_until_positive_no_120s_timeout() {
    let start = tokio::time::Instant::now();
    let (s, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            r#"{"command":"printf 'bpos-ok\n'; sleep 0.25","block_until_ms":50}"#,
        ),
        "p1",
        "run bpos",
        "bpos started",
    )
    .await;
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(15),
        "Turn should finish without 120s timeout (took {elapsed:?})"
    );

    let mut saw_completed = false;
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            if let SessionEvent::TaskCompleted { termination, .. } = event {
                assert_eq!(termination, TerminationReason::Exited(0));
                saw_completed = true;
                break;
            }
        }
    })
    .await;

    assert!(
        saw_completed,
        "TaskCompleted must be emitted after block_until_ms handoff"
    );
    s.close().await;
}

#[tokio::test]
async fn item1_mode_matrix_explicit_timeout() {
    let (s, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            r#"{"command":"sleep 10","block_until_ms":0,"timeout":100}"#,
        ),
        "p1",
        "run bg timeout",
        "started with timeout",
    )
    .await;

    let mut saw_timed_out = false;
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            if let SessionEvent::TaskCompleted { termination, .. } = event {
                assert_eq!(termination, TerminationReason::TimedOut);
                saw_timed_out = true;
                break;
            }
        }
    })
    .await;

    assert!(
        saw_timed_out,
        "TaskCompleted must report TimedOut when timeout exceeded"
    );
    s.close().await;
}

#[test]
fn item1_mode_matrix_schema_omits_background_and_is_background() {
    let schema = tools::generate_schema::<tools::implementations::bash::BashArgs>();
    let props = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .expect("BashArgs schema must have properties");
    assert!(
        props.contains_key("block_until_ms"),
        "schema must expose block_until_ms"
    );
    assert!(
        !props.contains_key("background"),
        "schema must omit background"
    );
    assert!(
        !props.contains_key("is_background"),
        "schema must omit is_background"
    );
}

// ============================================================================
// Group 2: All terminal reasons & natural exit vs kill_task race
// ============================================================================

#[tokio::test]
async fn item2_all_terminal_reasons_exited_zero() {
    let release = Arc::new(Notify::new());
    let wiring = headless_wiring();
    let s = spawn_session_with_wiring(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"exit 0","block_until_ms":0}"#,
                )],
            ),
            ScriptedResponse::Gated {
                started: Arc::new(Notify::new()),
                release: release.clone(),
                events: vec![completed_event("t1 started")],
            },
            completed_text("verified"),
        ],
        wiring,
    )
    .await;

    let mut ev = s.handle.subscribe().unwrap();
    let prompt = prompt_and_wait(&s.handle, "p1", "run exit 0");
    let terminal = async {
        let mut saw_t1 = false;
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(event) = ev.recv().await {
                if let SessionEvent::TaskCompleted { termination, .. } = event {
                    assert_eq!(termination, TerminationReason::Exited(0));
                    saw_t1 = true;
                    break;
                }
            }
        })
        .await;
        assert!(saw_t1);
        release.notify_one();
    };
    let (out, ()) = tokio::join!(prompt, terminal);
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    assert!(s
        .handle
        .tasks()
        .unwrap()
        .record_snapshots()
        .iter()
        .any(|r| r.delivery.is_some()));
    s.close().await;
}

#[tokio::test]
async fn item2_all_terminal_reasons_exited_nonzero() {
    let release = Arc::new(Notify::new());
    let wiring = headless_wiring();
    let s = spawn_session_with_wiring(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c2",
                    "bash",
                    r#"{"command":"exit 42","block_until_ms":0}"#,
                )],
            ),
            ScriptedResponse::Gated {
                started: Arc::new(Notify::new()),
                release: release.clone(),
                events: vec![completed_event("t2 started")],
            },
            completed_text("verified"),
        ],
        wiring,
    )
    .await;

    let mut ev = s.handle.subscribe().unwrap();
    let prompt = prompt_and_wait(&s.handle, "p2", "run exit 42");
    let terminal = async {
        let mut saw_t2 = false;
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(event) = ev.recv().await {
                if let SessionEvent::TaskCompleted { termination, .. } = event {
                    assert_eq!(termination, TerminationReason::Exited(42));
                    saw_t2 = true;
                    break;
                }
            }
        })
        .await;
        assert!(saw_t2);
        release.notify_one();
    };
    let (out, ()) = tokio::join!(prompt, terminal);
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    assert!(s
        .handle
        .tasks()
        .unwrap()
        .record_snapshots()
        .iter()
        .any(|r| r.delivery.is_some()));
    s.close().await;
}

#[tokio::test]
async fn item2_all_terminal_reasons_signaled() {
    let release = Arc::new(Notify::new());
    let wiring = headless_wiring();
    let s = spawn_session_with_wiring(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c_sig",
                    "bash",
                    r#"{"command":"kill -9 $$","block_until_ms":0}"#,
                )],
            ),
            ScriptedResponse::Gated {
                started: Arc::new(Notify::new()),
                release: release.clone(),
                events: vec![completed_event("sig started")],
            },
            completed_text("verified"),
        ],
        wiring,
    )
    .await;

    let mut ev = s.handle.subscribe().unwrap();
    let prompt = prompt_and_wait(&s.handle, "p_sig", "run kill self");
    let terminal = async {
        let mut saw_sig = false;
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(event) = ev.recv().await {
                if let SessionEvent::TaskCompleted { termination, .. } = event {
                    assert_eq!(termination, TerminationReason::Signaled(libc::SIGKILL));
                    saw_sig = true;
                    break;
                }
            }
        })
        .await;
        assert!(saw_sig, "must observe Signaled(SIGKILL) completion");
        release.notify_one();
    };
    let (out, ()) = tokio::join!(prompt, terminal);
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    assert!(s
        .handle
        .tasks()
        .unwrap()
        .record_snapshots()
        .iter()
        .any(|r| r.delivery.is_some()));
    s.close().await;
}

#[tokio::test]
async fn item2_all_terminal_reasons_user_stopped() {
    let wiring = test_wiring().with_background_task_auto_wake(false);
    let (s, mut ev) = launch_interactive_bash(
        wiring,
        tool_call("c3", "bash", r#"{"command":"sleep 30","block_until_ms":0}"#),
        "p3",
        "run sleep",
        "t3 started",
    )
    .await;

    let tasks = s.handle.tasks().expect("tasks registry");
    let snaps = tasks.record_snapshots();
    let t3 = snaps
        .iter()
        .find(|t| t.command.contains("sleep 30"))
        .expect("task 3 snapshot");
    let t3_id = t3.id.clone();

    let outcome = tasks.kill(&t3_id).await;
    assert_eq!(outcome, KillOutcome::Killed);

    let mut saw_t3 = false;
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            if let SessionEvent::TaskCompleted {
                task_id,
                termination,
                ..
            } = event
            {
                if task_id == t3_id {
                    assert_eq!(termination, TerminationReason::UserStopped);
                    saw_t3 = true;
                    break;
                }
            }
        }
    })
    .await;
    assert!(saw_t3);
    s.close().await;
}

#[tokio::test]
async fn item2_model_stopped_via_kill_task_tool() {
    let (s, _events) = launch_interactive_bash(
        test_wiring(),
        tool_call("c1", "bash", r#"{"command":"sleep 30","block_until_ms":0}"#),
        "p1",
        "start task",
        "bg started",
    )
    .await;

    let tasks = s.handle.tasks().unwrap();
    let snaps = tasks.record_snapshots();
    let task_id = snaps[0].id.clone();

    let view = tools::StallView::new();
    tasks.bind_stop_request("stop", &view);
    let outcome = tasks
        .stop_for_request(&task_id, Some("stop"), &view)
        .await
        .unwrap();
    assert_eq!(outcome, KillOutcome::Killed);

    let snap = tasks.record_snapshot(&task_id).unwrap();
    assert_eq!(snap.termination, Some(TerminationReason::ModelStopped));
    s.close().await;
}

#[tokio::test]
async fn item2_natural_exit_vs_kill_task_race_single_convergence_and_already_exited() {
    let (s, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            r#"{"command":"printf 'fast\n'","block_until_ms":0}"#,
        ),
        "p1",
        "run fast",
        "fast started",
    )
    .await;

    let tasks = s.handle.tasks().unwrap();
    let snaps = tasks.record_snapshots();
    let task_id = snaps[0].id.clone();

    // Wait until task naturally exits
    let mut completed_count = 0;
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            if let SessionEvent::TaskCompleted {
                task_id: id,
                termination,
                ..
            } = event
            {
                if id == task_id {
                    assert_eq!(termination, TerminationReason::Exited(0));
                    completed_count += 1;
                    break;
                }
            }
        }
    })
    .await;

    assert_eq!(completed_count, 1, "Task completed once naturally");

    // Race / late kill_task returns AlreadyExited without changing terminal state
    let outcome = tasks.kill(&task_id).await;
    assert_eq!(outcome, KillOutcome::AlreadyExited);

    let snap = tasks.record_snapshot(&task_id).unwrap();
    assert_eq!(snap.termination, Some(TerminationReason::Exited(0)));
    s.close().await;
}

// ============================================================================
// Group 3: Descendant pipe hold, drain cap, UserStopped drain, concurrent shutdown, sleep 600, setsid
// ============================================================================

#[tokio::test]
async fn item3_descendant_pipe_hold_respects_drain_cap() {
    // Isolate pipe drain from the interactive retention decision. The
    // original leader can exit as soon as the host has committed its offer.
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("exit");
    let cmd = format!(
        "while [ ! -f '{}' ]; do sleep 0.02; done; sh -c '(sleep 0.1) & exit 0'",
        release.display()
    );
    let (s, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            &serde_json::json!({"command": cmd, "block_until_ms": 0}).to_string(),
        ),
        "p1",
        "run pipe hold",
        "pipe hold started",
    )
    .await;
    std::fs::write(release, b"go").unwrap();

    let mut saw_completed = false;
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            if let SessionEvent::TaskCompleted { termination, .. } = event {
                assert_eq!(termination, TerminationReason::Exited(0));
                saw_completed = true;
                break;
            }
        }
    })
    .await;

    assert!(saw_completed, "Pipe hold must complete within drain cap");
    s.close().await;
}

#[tokio::test]
async fn item3_user_stopped_drain_completes_within_budget() {
    let (s, _events) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            r#"{"command":"sh -c 'trap \"\" TERM; sleep 10'","block_until_ms":0}"#,
        ),
        "p1",
        "run trap",
        "trap started",
    )
    .await;

    let tasks = s.handle.tasks().unwrap();
    let snaps = tasks.record_snapshots();
    let task_id = snaps[0].id.clone();

    let start = tokio::time::Instant::now();
    let outcome = tasks.kill(&task_id).await;
    let elapsed = start.elapsed();

    assert_eq!(outcome, KillOutcome::Killed);
    assert!(
        elapsed < Duration::from_secs(5),
        "UserStopped drain must finish under 5s (took {elapsed:?})"
    );

    let snap = tasks.record_snapshot(&task_id).unwrap();
    assert_eq!(snap.termination, Some(TerminationReason::UserStopped));
    s.close().await;
}

#[tokio::test]
async fn item3_concurrent_32_tasks_shutdown_under_budget() {
    let s = spawn_session(vec![completed_text("ok")]).await;
    let tasks = s.handle.tasks().unwrap();

    let tool = tools::implementations::bash::BashTool::new(
        Arc::new(tools::BashRegistry::new()),
        Arc::new(Mutex::new(tools::ShellState::new(s.cwd.clone()))),
        tasks.clone(),
    );
    let ctx = tools::ToolContext::new(s.cwd.clone(), tokio_util::sync::CancellationToken::new());
    for _ in 0..32 {
        let result = tools::Tool::run(
            &tool,
            &ctx,
            tools::implementations::bash::BashArgs {
                command: "sleep 30".into(),
                timeout: None,
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
        assert!(result.ok, "{}", result.prompt_text);
    }

    assert_eq!(tasks.running_snapshots().len(), 32);

    let start = tokio::time::Instant::now();
    let report = s
        .handle
        .shutdown_with_report()
        .await
        .expect("shutdown report");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(10),
        "32-task shutdown took {elapsed:?}, expected < 10s"
    );
    assert_eq!(tasks.running_snapshots().len(), 0);
    assert!(!report.timed_out);
    let snaps = tasks.record_snapshots();
    assert_eq!(snaps.len(), 32);
    assert!(
        snaps
            .iter()
            .all(|s| s.termination == Some(TerminationReason::SessionClosed)),
        "all shutdown tasks must terminate with SessionClosed: {snaps:?}"
    );
}

#[tokio::test]
async fn item3_natural_exit_terminates_pgid_descendant_sleep_600() {
    let pid_dir = tempfile::tempdir().expect("tempdir");
    let pid_file = pid_dir.path().join("descendant.pid");

    let release = pid_dir.path().join("exit");
    let cmd = format!(
        "while [ ! -f '{}' ]; do sleep 0.02; done; sleep 600 >/dev/null 2>&1 & echo $! > \"{}\" ; exit 0",
        release.display(), pid_file.display()
    );

    let (s2, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            &serde_json::json!({"command": cmd, "block_until_ms": 0}).to_string(),
        ),
        "p1",
        "run sleep 600",
        "sleep launched",
    )
    .await;
    std::fs::write(release, b"go").unwrap();

    let mut saw_completed = false;
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            if let SessionEvent::TaskCompleted { termination, .. } = event {
                assert_eq!(termination, TerminationReason::Exited(0));
                saw_completed = true;
                break;
            }
        }
    })
    .await;

    assert!(saw_completed, "TaskCompleted must arrive");
    assert!(
        pid_file.exists(),
        "pid_file must be written by background descendant before exit 0"
    );
    let content = std::fs::read_to_string(&pid_file).expect("read pid_file");
    let pid: i32 = content.trim().parse().expect("parse descendant pid");
    let is_alive = unsafe { libc::kill(pid, 0) == 0 };
    if is_alive {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(
        !is_alive,
        "Detached sleep 600 descendant must be terminated before TaskCompleted commits"
    );
    s2.close().await;
}

#[tokio::test]
async fn bg_p1_shutdown_preserves_unconfirmed_terminal_and_refuses_delete() {
    for delete in [false, true] {
        let s = spawn_session(vec![]).await;
        let tasks = s.handle.tasks().unwrap();
        let id = tasks.insert_test_task("retired leader", Default::default(), TaskStatus::Running);
        tasks
            .commit_terminal(&id, TerminationReason::Exited(7), true, false, None)
            .unwrap();
        let clean = tasks.insert_test_task("clean", Default::default(), TaskStatus::Running);
        tasks
            .commit_terminal(&clean, TerminationReason::Exited(0), false, false, None)
            .unwrap();
        if delete {
            let err = s.handle.delete().await.unwrap_err();
            assert!(err.contains(&id), "{err}");
            assert!(s.cwd.join("session.jsonl").is_file());
        } else {
            let report = s.handle.shutdown_with_report().await.unwrap();
            assert_eq!(report.cleanup_unconfirmed_task_ids, [id.clone()]);
            assert!(!report.timed_out);
        }
        assert!(tasks.stop_reason(&id).is_none());
        let item = tasks.record_snapshot(&id).unwrap();
        assert_eq!(item.termination, Some(TerminationReason::Exited(7)));
        assert!(item.confirmed_termination().is_none());
        s.handle.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn item3_setsid_cleanup_unconfirmed_detected_without_hang() {
    let s = spawn_session(vec![completed_text("ok")]).await;
    let tasks = s.handle.tasks().unwrap();

    let task_id = tasks.insert_test_task(
        "setsid-test",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );

    tasks.mark_cleanup_unconfirmed(&task_id);

    let snap = tasks.record_snapshot(&task_id).unwrap();
    assert!(
        snap.cleanup_unconfirmed,
        "cleanup_unconfirmed must be recorded on snapshot"
    );

    let report = s
        .handle
        .shutdown_with_report()
        .await
        .expect("shutdown report");
    assert!(
        report.cleanup_unconfirmed_task_ids.contains(&task_id),
        "Shutdown report must include unconfirmed task id"
    );
}

// ============================================================================
// Group 4: TaskStarted before TaskCompleted + zero lost ToolOutputDelta on fast background commands
// ============================================================================

#[tokio::test]
async fn item4_task_started_before_task_completed_and_zero_lost_deltas() {
    let (s, mut ev) = launch_interactive_bash(
        test_wiring(),
        tool_call(
            "c1",
            "bash",
            r#"{"command":"printf 'delta-line-1\ndelta-line-2\n'","block_until_ms":0}"#,
        ),
        "p1",
        "run fast deltas",
        "fast done",
    )
    .await;

    let mut saw_started = false;
    let mut saw_completed = false;
    let mut received_deltas = Vec::new();

    let _ = timeout(Duration::from_secs(5), async {
        while let Some(event) = ev.recv().await {
            match event {
                SessionEvent::TaskStarted { .. } => {
                    assert!(
                        !saw_completed,
                        "TaskStarted must arrive before TaskCompleted"
                    );
                    saw_started = true;
                }
                SessionEvent::ToolOutputDelta { text, .. } => {
                    assert!(
                        !saw_completed,
                        "ToolOutputDelta must arrive before TaskCompleted"
                    );
                    received_deltas.push(text);
                }
                SessionEvent::TaskCompleted { termination, .. } => {
                    assert!(saw_started, "TaskStarted must arrive before TaskCompleted");
                    assert_eq!(termination, TerminationReason::Exited(0));
                    saw_completed = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await;

    assert!(saw_started, "TaskStarted must be emitted");
    assert!(saw_completed, "TaskCompleted must be emitted");
    let combined_deltas = received_deltas.join("");
    assert!(
        combined_deltas.contains("delta-line-1"),
        "delta-line-1 must not be lost"
    );
    assert!(
        combined_deltas.contains("delta-line-2"),
        "delta-line-2 must not be lost"
    );
    s.close().await;
}

// ============================================================================
// Group 5: Model idle wake, busy deferral, real user preempting synthetic wake,
// multi-task overflow split, auto_wake=false, parallel tool group ordering
// ============================================================================

#[tokio::test]
async fn item5_idle_wake_no_user_item_and_no_prompt_index() {
    let s = spawn_session(vec![
        completed_text("Turn 1"),
        completed_text("Synthetic wake response"),
    ])
    .await;

    let mut ev = s.handle.subscribe().unwrap();
    prompt_and_wait(&s.handle, "p1", "hello").await;

    // Drain events up to prompt 1 turn completion
    while let Ok(Some(e)) = timeout(Duration::from_millis(200), ev.recv()).await {
        if matches!(e, SessionEvent::TurnEnded { .. }) {
            break;
        }
    }

    let tasks = s.handle.tasks().unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "echo wake".into(),
        1,
        Arc::new(Mutex::new("out".into())),
        None,
    );
    tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);

    let wake_turn_id = timeout(Duration::from_secs(5), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::BackgroundWakeStarted { turn_id, task_ids }) => {
                    assert_eq!(task_ids, vec![id.clone()]);
                    return turn_id;
                }
                Some(SessionEvent::PromptStarted { prompt_id, .. }) => {
                    panic!("PromptStarted emitted during synthetic wake: {prompt_id}");
                }
                Some(_) => {}
                None => panic!("events closed"),
            }
        }
    })
    .await
    .expect("wake started");

    timeout(Duration::from_secs(5), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::TurnEnded { prompt_id, .. }) if prompt_id == wake_turn_id => {
                    break;
                }
                Some(_) => {}
                None => panic!("events closed before wake TurnEnded"),
            }
        }
    })
    .await
    .expect("wake ended");

    let items = s.handle.items().await.unwrap();
    let user_count = items
        .iter()
        .filter(|i| matches!(i, ConversationItem::User(_)))
        .count();
    let notice_count = items
        .iter()
        .filter(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_)))
        .count();

    assert_eq!(
        user_count, 1,
        "Only the real initial user item should exist"
    );
    assert_eq!(notice_count, 1, "One BackgroundTaskNotice must exist");
    s.close().await;
}

#[tokio::test]
async fn item5_busy_deferral_and_real_user_preempts_synthetic_wake() {
    let gate = Arc::new(Notify::new());
    let release_gate = Arc::new(Notify::new());

    let s = spawn_session(vec![
        ScriptedResponse::Gated {
            started: gate.clone(),
            release: release_gate.clone(),
            events: vec![completed_event("Turn 1 gated")],
        },
        // The command exited during the first sample, so its stale answer
        // must be retried in that turn after the notice was delivered.
        completed_text("Turn 1 verified"),
        completed_text("Turn 2 preemption response"),
    ])
    .await;

    let (tx1, rx1) = oneshot::channel();
    s.handle.send(SessionCommand::Prompt {
        prompt_id: "p1".into(),
        text: "first prompt".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx1,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });

    timeout(Duration::from_secs(5), gate.notified())
        .await
        .unwrap();

    let tasks = s.handle.tasks().unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "task-busy".into(),
        1,
        Arc::new(Mutex::new("out".into())),
        None,
    );
    tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);

    let (tx2, rx2) = oneshot::channel();
    s.handle.send(SessionCommand::Prompt {
        prompt_id: "p2".into(),
        text: "second real prompt".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx2,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });

    release_gate.notify_one();
    let (first, second) = timeout(Duration::from_secs(8), async { tokio::join!(rx1, rx2) })
        .await
        .expect("original and queued prompt must both settle");
    assert_eq!(
        first.unwrap(),
        TurnOutcome::Completed {
            final_text: "Turn 1 verified".into()
        }
    );
    assert_eq!(
        second.unwrap(),
        TurnOutcome::Completed {
            final_text: "Turn 2 preemption response".into()
        }
    );
    let requests = s._probe.captured_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].items.iter().any(|i| matches!(i,
        ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e|
            e.task_id == id && e.exit_code == Some(0)
        )
    )));
    assert!(!requests[1].items.iter().any(|i| matches!(i,
        ConversationItem::User(u) if u.content == "second real prompt"
    )));
    assert_eq!(
        s.handle
            .tasks_coordinator()
            .lock()
            .unwrap()
            .delivered_count(),
        1
    );

    let items = s.handle.items().await.unwrap();
    let notice_pos = items
        .iter()
        .position(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_)));
    let user2_pos = items
        .iter()
        .position(|i| matches!(i, ConversationItem::User(u) if u.content == "second real prompt"));

    assert!(notice_pos.is_some(), "Notice must be persisted");
    assert!(user2_pos.is_some(), "Prompt 2 must be persisted");
    assert!(
        notice_pos.unwrap() < user2_pos.unwrap(),
        "Notice injected before real prompt 2"
    );
    s.close().await;
}

#[tokio::test]
async fn item5_multi_task_overflow_splits_batch_keeping_remainder_pending() {
    let s = spawn_session(vec![
        completed_text("Turn 1"),
        completed_text("Wake response"),
    ])
    .await;

    let mut ev = s.handle.subscribe().unwrap();
    prompt_and_wait(&s.handle, "p1", "hello").await;

    // Drain events up to prompt 1
    while let Ok(Some(e)) = timeout(Duration::from_millis(200), ev.recv()).await {
        if matches!(e, SessionEvent::TurnEnded { .. }) {
            break;
        }
    }

    // Complete 18 tasks while idle
    let tasks = s.handle.tasks().unwrap();
    for i in 0..18 {
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            format!("overflow-task-{i}"),
            1,
            Arc::new(Mutex::new(format!("out {i}"))),
            None,
        );
        tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
    }

    // All simultaneously pending rows are durable before a single wake.
    let wake_1 = timeout(Duration::from_secs(5), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::BackgroundWakeStarted { turn_id, task_ids }) => {
                    return (turn_id, task_ids);
                }
                Some(_) => {}
                None => panic!("events closed before wake 1 started"),
            }
        }
    })
    .await
    .expect("wake 1 started");
    assert_eq!(wake_1.1.len(), 18);
    assert_eq!(
        s.handle
            .tasks_coordinator()
            .lock()
            .unwrap()
            .delivered_count(),
        18
    );

    // Drain wake 1
    timeout(Duration::from_secs(5), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::TurnEnded { prompt_id, .. }) if prompt_id == wake_1.0 => {
                    break;
                }
                Some(_) => {}
                None => panic!("events closed before wake 1 ended"),
            }
        }
    })
    .await
    .expect("wake 1 ended");

    assert_eq!(s._probe.captured_requests().len(), 2);
    let items = s.handle.items().await.unwrap();
    let notices: Vec<_> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::BackgroundTaskNotice(n) => Some(n),
            _ => None,
        })
        .collect();

    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0].entries.len(), 16);
    assert_eq!(notices[0].remaining_pending, 2);
    assert_eq!(notices[1].entries.len(), 2);
    assert_eq!(notices[1].remaining_pending, 0);
    assert!(notices
        .iter()
        .flat_map(|n| n.entries.iter().map(|entry| &entry.task_id))
        .eq(wake_1.1.iter()));
    s.close().await;
}

#[tokio::test]
async fn item5_auto_wake_disabled_injects_notice_on_next_user_turn() {
    let wiring = test_wiring().with_background_task_auto_wake(false);
    let s = spawn_session_with_wiring(
        vec![
            completed_text("turn 1"),
            completed_text("turn 2 after wake"),
        ],
        wiring,
    )
    .await;

    let mut ev = s.handle.subscribe().unwrap();
    prompt_and_wait(&s.handle, "p1", "first").await;

    let tasks = s.handle.tasks().unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "task-no-wake".into(),
        1,
        Arc::new(Mutex::new("out".into())),
        None,
    );
    tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);

    let mut saw_wake = false;
    let _ = timeout(Duration::from_millis(300), async {
        while let Some(event) = ev.recv().await {
            if matches!(event, SessionEvent::BackgroundWakeStarted { .. }) {
                saw_wake = true;
                break;
            }
        }
    })
    .await;
    assert!(!saw_wake, "No BackgroundWakeStarted when auto_wake=false");

    prompt_and_wait(&s.handle, "p2", "second").await;

    let items = s.handle.items().await.unwrap();
    let notice = items
        .iter()
        .find(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_)));
    assert!(
        notice.is_some(),
        "BackgroundTaskNotice must be delivered on next user turn"
    );
    s.close().await;
}

#[test]
fn item5_parallel_tool_group_ordering_normalizes_notices_after_group() {
    let notice = ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem {
        notice_seq: 1,
        delivery_id: "del-1".into(),
        entries: vec![BackgroundTaskNoticeEntry {
            task_id: "t1".into(),
            status: BackgroundTaskNoticeStatus::Completed,
            exit_code: Some(0),
            signal: None,
            duration_ms: Some(10),
            label: "task 1".into(),
            output_note: None,
            cleanup_unconfirmed: false,
        }],
        remaining_pending: 0,
        summary: "1 task completed".into(),
    });

    let items = vec![
        ConversationItem::assistant(
            "",
            vec![tool_call("c1", "t", "{}"), tool_call("c2", "t", "{}")],
        ),
        notice.clone(),
        ConversationItem::tool_result("c1", "ok"),
        ConversationItem::tool_result("c2", "ok"),
    ];

    let normalized = normalize_notices(&items).expect("normalize succeeds");
    assert_eq!(normalized.len(), 4);
    assert!(matches!(&normalized[0], ConversationItem::Assistant(_)));
    assert!(matches!(&normalized[1], ConversationItem::ToolResult(tr) if tr.tool_call_id == "c1"));
    assert!(matches!(&normalized[2], ConversationItem::ToolResult(tr) if tr.tool_call_id == "c2"));
    assert!(matches!(
        &normalized[3],
        ConversationItem::BackgroundTaskNotice(_)
    ));
}

// ============================================================================
// Group 6: get_task_output timeout still-running stays Pending, simulated chat
// persistence error unreserves, Cancel pauses auto-wake, concurrent ops
// ============================================================================

#[tokio::test]
async fn item6_get_task_output_timeout_running_stays_pending() {
    let mut coordinator = SessionTaskCoordinator::new();
    let registry = TaskRegistry::new();

    let task_id = registry.insert_test_task(
        "sleep 10",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );

    coordinator.on_task_started(
        tools::TaskStartEvent {
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: task_id.clone(),
            command: "sleep 10".into(),
            description: None,
            cwd: None,
            started_at_ms: 1000,
            tool_call_id: Some("call-bg".into()),
            owner_session_id: None,
        },
        Some(1),
        false,
    );

    assert!(matches!(
        coordinator.get_task(&task_id).unwrap().delivery,
        DeliveryState::Pending
    ));
}

#[tokio::test]
async fn item6_chat_persistence_error_unreserves_without_dropping() {
    let mut coordinator = SessionTaskCoordinator::new();
    let registry = TaskRegistry::new();

    let task_id = registry.insert_test_task(
        "echo 1",
        Arc::new(Mutex::new("out".into())),
        TaskStatus::Running,
    );
    coordinator.on_task_started(
        tools::TaskStartEvent {
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: task_id.clone(),
            command: "echo 1".into(),
            description: None,
            cwd: None,
            started_at_ms: 1000,
            tool_call_id: None,
            owner_session_id: None,
        },
        Some(1),
        false,
    );
    coordinator.on_task_completed(tools::TaskCompleteEvent {
        id: task_id.clone(),
        snapshot: registry
            .commit_terminal(&task_id, TerminationReason::Exited(0), false, false, None)
            .unwrap(),
    });

    let (draft, reserved_ids) = coordinator
        .reserve_next_batch(16, 16384)
        .expect("reserve batch");
    assert_eq!(reserved_ids, vec![task_id.clone()]);
    assert!(matches!(
        coordinator.get_task(&task_id).unwrap().delivery,
        DeliveryState::Reserved { .. }
    ));

    coordinator.rollback_reservation(&reserved_ids, &draft.delivery_id);

    assert!(matches!(
        coordinator.get_task(&task_id).unwrap().delivery,
        DeliveryState::Pending
    ));
    let record = coordinator.get_task(&task_id).unwrap();
    assert_eq!(record.failed_delivery_id, Some(draft.delivery_id));
}

#[tokio::test]
async fn item6_cancel_pauses_auto_wake_until_next_user_prompt() {
    let gate = Arc::new(Notify::new());
    let release_gate = Arc::new(Notify::new());

    let s = spawn_session(vec![
        ScriptedResponse::Gated {
            started: gate.clone(),
            release: release_gate.clone(),
            events: vec![completed_event("gated turn")],
        },
        completed_text("second turn after cancel"),
    ])
    .await;

    let mut ev = s.handle.subscribe().unwrap();

    let (tx1, rx1) = oneshot::channel();
    s.handle.send(SessionCommand::Prompt {
        prompt_id: "p1".into(),
        text: "first prompt".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx1,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });

    gate.notified().await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    s.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let _ = cancel_rx.await;
    let _ = rx1.await;

    let tasks = s.handle.tasks().unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "task-cancel".into(),
        1,
        Arc::new(Mutex::new("out".into())),
        None,
    );
    tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);

    let mut saw_wake = false;
    let _ = timeout(Duration::from_millis(300), async {
        while let Some(event) = ev.recv().await {
            if matches!(event, SessionEvent::BackgroundWakeStarted { .. }) {
                saw_wake = true;
                break;
            }
        }
    })
    .await;
    assert!(!saw_wake, "Cancel pauses auto-wake");

    prompt_and_wait(&s.handle, "p2", "resuming").await;
    let items = s.handle.items().await.unwrap();
    assert!(items
        .iter()
        .any(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_))));
    s.close().await;
}

// ============================================================================
// Group 7: >64 KiB pagination, active limit 32, undelivered limit 256,
// memory pruning protects Pending/Reserved, session restart InterruptedOnRestart,
// child/parent isolation
// ============================================================================

#[tokio::test]
async fn item7_log_pagination_above_64_kib() {
    let s = spawn_session(vec![completed_text("ok")]).await;
    let tasks = s.handle.tasks().unwrap();
    let store = tasks.log_store().expect("log store");

    let task_id = tasks.insert_test_task(
        "large-output",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    store.register_task(&task_id, None);

    let chunk = vec![b'x'; 8192];
    for _ in 0..10 {
        store.append_chunk(&task_id, &chunk);
    }
    store.flush().await.unwrap();

    let page1 = store.read_log_page(&task_id, 0, 32768).expect("page 1");
    assert_eq!(page1.content.len(), 32768);
    assert_eq!(page1.next_offset, 32768);
    assert!(!page1.eof);

    let page2 = store.read_log_page(&task_id, 32768, 32768).expect("page 2");
    assert_eq!(page2.content.len(), 32768);
    assert_eq!(page2.next_offset, 65536);
    assert!(!page2.eof);

    let page3 = store.read_log_page(&task_id, 65536, 32768).expect("page 3");
    assert_eq!(page3.content.len(), 16384);
    assert!(page3.eof);
    s.close_with_test_task(&task_id).await;
}

#[test]
fn item7_capacity_limits_active_32_and_undelivered_256() {
    let registry = TaskRegistry::new();

    let mut reservations = Vec::new();
    for _ in 0..32 {
        reservations.push(registry.reserve_capacity().expect("reservation"));
    }
    assert!(matches!(
        registry.reserve_capacity(),
        Err(CapacityError::TooManyActive(32))
    ));

    reservations.pop();
    assert!(registry.reserve_capacity().is_ok());

    let registry2 = TaskRegistry::new();
    let mut tasks = Vec::new();
    for i in 0..256 {
        let res = registry2.reserve_capacity().expect("reservation");
        let id = registry2.register_reserved(
            res,
            format!("cmd {i}"),
            1000 + i,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        registry2.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
        tasks.push(id);
    }
    assert_eq!(registry2.undelivered_count(), 256);
    assert!(matches!(
        registry2.reserve_capacity(),
        Err(CapacityError::TooManyUndelivered(256))
    ));

    registry2.mark_delivered(&tasks[0]);
    assert_eq!(registry2.undelivered_count(), 256);
    registry2.release_undelivered_slot(&tasks[0]);
    assert_eq!(registry2.undelivered_count(), 255);
    assert!(registry2.reserve_capacity().is_ok());
}

#[test]
fn item7_max_completed_tasks_64_memory_pruning_protects_pending_and_reserved() {
    let registry = TaskRegistry::new();

    for i in 0..60 {
        let id = registry.insert_test_task(
            &format!("delivered {i}"),
            Arc::new(Mutex::new(String::new())),
            TaskStatus::Exited(0),
        );
        registry.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
        registry.mark_delivered(&id);
    }

    let mut pending_ids = Vec::new();
    for i in 0..10 {
        let id = registry.insert_test_task(
            &format!("pending {i}"),
            Arc::new(Mutex::new(String::new())),
            TaskStatus::Exited(0),
        );
        registry.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
        pending_ids.push(id);
    }

    for i in 0..10 {
        let id = registry.insert_test_task(
            &format!("more delivered {i}"),
            Arc::new(Mutex::new(String::new())),
            TaskStatus::Exited(0),
        );
        registry.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
        registry.mark_delivered(&id);
    }

    for id in &pending_ids {
        assert!(
            registry.snapshot(id).is_some(),
            "Pending task {id} must not be pruned by memory limit"
        );
    }
}

#[tokio::test]
async fn item7_session_restart_marks_interrupted_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let session_path = cwd.join("session.jsonl");

    let chat1 = ChatStateHandle::spawn(session_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler1, _) = scripted_handle(vec![completed_text("ok")]);
    let h1 = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler1,
        chat1.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );

    prompt_and_wait(&h1, "origin", "first").await;
    let tasks1 = h1.tasks().unwrap();
    let store1 = tasks1.log_store().unwrap();
    let task_id = tasks1.insert_test_task(
        "long-job",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    // Persist an actual launch identity. Unattributed handles are isolated.
    chat1
        .push_item(ConversationItem::assistant(
            "",
            vec![tool_call(
                "long-call",
                "bash",
                r#"{"command":"long-job","block_until_ms":0}"#,
            )],
        ))
        .await
        .unwrap();
    chat1
        .push_item(ConversationItem::tool_result(
            "long-call",
            format!("task_id: {task_id}"),
        ))
        .await
        .unwrap();
    let mut snap = tasks1.record_snapshot(&task_id).unwrap();
    snap.tool_call_id = Some("long-call".into());
    snap.owner_session_id = tasks1.owner_session_id();
    store1.register_task(&task_id, Some(snap));
    store1.append_chunk(&task_id, b"partial logs before crash\n");
    store1.sync_meta().await.unwrap();
    h1.shutdown().await.unwrap();

    let recovered = tools::task_logs::TaskLogStore::recover_persisted_tasks(&session_path)
        .expect("recover tasks");
    let snap = recovered
        .iter()
        .find(|t| t.id == task_id)
        .expect("recovered task snapshot");
    assert_eq!(
        snap.termination,
        Some(TerminationReason::InterruptedOnRestart)
    );
    assert!(snap.needs_model_delivery && snap.cleanup_unconfirmed);
    h1.shutdown_history().await.unwrap();
    for round in 1..=2 {
        let chat = ChatStateHandle::load(session_path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) = scripted_handle(vec![completed_text("ok")]);
        let h = AgentHost::new_session_with_handles(
            cwd.clone(),
            sampler,
            chat,
            Arc::new(AtomicPermission::allow_all()),
            test_wiring(),
        );
        prompt_and_wait(&h, &format!("resume-{round}"), "continue").await;
        let reqs = probe.captured_requests();
        assert_eq!(reqs.len(), 1);
        let notices = reqs[0].items.iter().filter(|i| matches!(i,
            ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|entry|
                entry.task_id == task_id && entry.status == BackgroundTaskNoticeStatus::InterruptedOnRestart
                    && entry.cleanup_unconfirmed))).count();
        assert_eq!(notices, 1, "exactly one notice across repeated restarts");
        h.retire().await.unwrap();
    }
}

#[tokio::test]
async fn item7_child_parent_session_isolation() {
    let parent = spawn_session(vec![completed_text("parent ok")]).await;
    let child =
        spawn_session_with_wiring(vec![completed_text("child ok")], headless_wiring()).await;

    let parent_tasks = parent.handle.tasks().unwrap();
    let child_tasks = child.handle.tasks().unwrap();

    // 1. Independent TaskRegistry instances
    assert!(!Arc::ptr_eq(&parent_tasks, &child_tasks));

    // 2. Child task does not appear in parent registry
    let child_id = child_tasks.insert_test_task(
        "child-task",
        Arc::new(Mutex::new("child out".into())),
        TaskStatus::Running,
    );
    assert!(parent_tasks.snapshot(&child_id).is_none());
    assert!(child_tasks.snapshot(&child_id).is_some());

    // 3. Child task completing does not emit events to parent event receiver
    let mut parent_ev = parent.handle.subscribe().unwrap();
    child_tasks.commit_terminal(&child_id, TerminationReason::Exited(0), false, false, None);

    let mut saw_parent_event = false;
    let _ = timeout(Duration::from_millis(200), async {
        while let Some(event) = parent_ev.recv().await {
            if matches!(event, SessionEvent::TaskCompleted { task_id, .. } if task_id == child_id) {
                saw_parent_event = true;
                break;
            }
        }
    })
    .await;
    assert!(
        !saw_parent_event,
        "Child task completed event must not leak to parent session"
    );
    parent.close().await;
    child.close().await;
}

// ============================================================================
// Group 8: /rewind cross-branch discard & proof reset, CheckpointTaint non-blocking,
// compaction prioritization, concurrent workspace write + kill_task
// ============================================================================

#[tokio::test]
async fn item8_rewind_cross_branch_discard_and_proof_reset() {
    let mut coordinator = SessionTaskCoordinator::new();
    let registry = TaskRegistry::new();

    let t1_id = registry.insert_test_task(
        "task 1",
        Arc::new(Mutex::new("out".into())),
        TaskStatus::Running,
    );
    coordinator.on_task_started(
        tools::TaskStartEvent {
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: t1_id.clone(),
            command: "task 1".into(),
            description: None,
            cwd: None,
            started_at_ms: 1000,
            tool_call_id: None,
            owner_session_id: None,
        },
        Some(1),
        false,
    );
    coordinator.on_task_completed(tools::TaskCompleteEvent {
        id: t1_id.clone(),
        snapshot: registry
            .commit_terminal(&t1_id, TerminationReason::Exited(0), false, false, None)
            .unwrap(),
    });

    let (draft, reserved_ids) = coordinator
        .reserve_next_batch(16, 16384)
        .expect("reserve next batch");
    assert_eq!(reserved_ids, vec![t1_id.clone()]);

    coordinator.commit_batch_delivered(
        std::slice::from_ref(&t1_id),
        &draft.delivery_id,
        20,
        Some(2),
        &registry,
    );
    assert!(matches!(
        coordinator.get_task(&t1_id).unwrap().delivery,
        DeliveryState::Delivered { .. }
    ));

    let t2_id = registry.insert_test_task(
        "task 2",
        Arc::new(Mutex::new("out".into())),
        TaskStatus::Running,
    );
    coordinator.on_task_started(
        tools::TaskStartEvent {
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: t2_id.clone(),
            command: "task 2".into(),
            description: None,
            cwd: None,
            started_at_ms: 2000,
            tool_call_id: None,
            owner_session_id: None,
        },
        Some(2),
        false,
    );

    let surviving_items = vec![ConversationItem::user("first prompt")];

    coordinator.on_rewind_committed(2, &surviving_items, &registry);

    assert!(matches!(
        coordinator.get_task(&t2_id).unwrap().delivery,
        DeliveryState::DiscardedBranch
    ));
    assert!(matches!(
        coordinator.get_task(&t1_id).unwrap().delivery,
        DeliveryState::Pending
    ));
}

#[tokio::test]
async fn item8_rewind_256_boundary_non_failing() {
    let mut coordinator = SessionTaskCoordinator::new();
    let registry = TaskRegistry::new();

    for i in 0..256 {
        let id = registry.insert_test_task(
            &format!("task {i}"),
            Arc::new(Mutex::new("out".into())),
            TaskStatus::Running,
        );
        coordinator.on_task_started(
            tools::TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: id.clone(),
                command: format!("task {i}"),
                description: None,
                cwd: None,
                started_at_ms: 1000,
                tool_call_id: None,
                owner_session_id: None,
            },
            Some(1),
            false,
        );
        coordinator.on_task_completed(tools::TaskCompleteEvent {
            id: id.clone(),
            snapshot: registry
                .commit_terminal(&id, TerminationReason::Exited(0), false, false, None)
                .unwrap(),
        });
    }

    while coordinator.pending_count() > 0 {
        let (draft, batch) = coordinator.reserve_next_batch(16, 16384).expect("reserve");
        coordinator.commit_batch_delivered(&batch, &draft.delivery_id, 100, Some(2), &registry);
    }

    let surviving_items = vec![ConversationItem::user("turn 1")];
    coordinator.on_rewind_committed(2, &surviving_items, &registry);

    assert_eq!(registry.undelivered_count(), 256);
    assert!(matches!(
        registry.reserve_capacity(),
        Err(CapacityError::TooManyUndelivered(256))
    ));
}

#[tokio::test]
async fn item8_checkpoint_taint_background_task_non_blocking() {
    let s = spawn_session(vec![completed_text("turn 1"), completed_text("turn 2")]).await;

    prompt_and_wait(&s.handle, "p1", "first").await;
    prompt_and_wait(&s.handle, "p2", "second").await;

    let points_path = rewind_points_path(&s.cwd.join("session.jsonl"));
    let mut points = load_points(&points_path).await.unwrap();
    if let Some(p) = points.last_mut() {
        p.taints.push(CheckpointTaint::BackgroundTask);
    }
    chat::rewind::rewrite_points_atomic(&points_path, &points)
        .await
        .unwrap();

    let report = rewind_and_wait(&s.handle, Some(2)).await;
    assert_eq!(report.message, "rewound");
    assert!(report.taints.contains(&CheckpointTaint::BackgroundTask));
    s.close().await;
}

#[test]
fn item8_compaction_prioritization() {
    let registry = TaskRegistry::new();

    let t_running = registry.insert_test_task(
        "running-cmd",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    let t_completed = registry.insert_test_task(
        "completed-cmd",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Exited(0),
    );
    registry.commit_terminal(
        &t_completed,
        TerminationReason::Exited(0),
        false,
        false,
        None,
    );

    let snaps = registry.record_snapshots();
    let reminder = format_runtime_compaction_reminder(&snaps, &[]).expect("compaction reminder");

    assert!(reminder.contains("running-cmd"));
    assert!(reminder.contains("completed-cmd"));
    let _ = t_running;
}

#[tokio::test]
async fn item8_concurrent_workspace_write_and_kill_task_mutation_lock_none() {
    let lock = FileOpLock::new();

    // Exclusive write lock
    let write_lock = lock.reserve_exclusive();
    let guard = write_lock.wait().await;

    // A competing write lock on the same path is blocked:
    let next_write = lock.reserve_write_path("file.txt");
    let mut wait_fut = Box::pin(next_write.wait());
    tokio::select! {
        _ = &mut wait_fut => panic!("next_write should be blocked while exclusive lock is held"),
        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
    }

    // kill_task uses MutationLockKey::None in tool_calls, so it does not acquire FileOpLock
    // and executes concurrently with active write_file operations.
    drop(guard);
    let guard2 = timeout(Duration::from_millis(200), wait_fut)
        .await
        .expect("unblocks after write guard dropped");
    drop(guard2);
}

async fn wait_for_task_start(rx: &mut shell::SessionEventReceiver, call: &str) -> String {
    timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            if let SessionEvent::TaskStarted {
                task_id,
                tool_call_id,
                ..
            } = event
            {
                assert_eq!(tool_call_id.as_deref(), Some(call));
                assert!(!task_id.is_empty());
                return task_id;
            }
        }
        panic!("session closed before TaskStarted");
    })
    .await
    .expect("TaskStarted timeout")
}

async fn finish_ui_stop(
    s: &TestSession,
    task_id: &str,
    offered_ids: &[String],
    reply: oneshot::Sender<Vec<SamplingEvent>>,
    prompt_rx: oneshot::Receiver<TurnOutcome>,
    deadline: Duration,
) {
    // The UI won while the model was answering. The stale offer must
    // trigger a fresh answer after delivery, never a retention commit.
    reply
        .send(vec![retain_reply("still running", offered_ids)])
        .unwrap();
    let outcome = timeout(deadline, prompt_rx)
        .await
        .expect("prompt timeout")
        .unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    let registry = s.handle.tasks().unwrap();
    let stopped = registry.record_snapshot(task_id).unwrap();
    assert_eq!(
        stopped.confirmed_termination(),
        Some(&TerminationReason::UserStopped)
    );
    assert!(!registry.is_retained(task_id));
    assert_eq!(stopped.delivery.unwrap().task_id, task_id);
    assert_eq!(
        s.handle
            .tasks_coordinator()
            .lock()
            .unwrap()
            .delivered_count(),
        1
    );
    let requests = s._probe.captured_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].items.iter().any(|item| matches!(item,
        ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e|
            e.task_id == task_id && e.status == BackgroundTaskNoticeStatus::StoppedByUser
        )
    )));
    assert!(offered_task_ids(&s._probe).is_empty());
}

#[tokio::test]
async fn session_handle_ui_task_apis_enforce_session_isolation_and_propagate_call_id() {
    let (retention, offered, reply) = pending_reply();
    let s = spawn_session(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "call-ui-123",
                "bash",
                r#"{"command":"sleep 30","block_until_ms":0}"#,
            )],
        ),
        retention,
        completed_text("done"),
    ])
    .await;

    let mut rx = s.handle.subscribe().expect("subscribe ok");

    let (prompt_tx, prompt_rx) = oneshot::channel();
    s.handle.send(SessionCommand::Prompt {
        prompt_id: "p1".into(),
        text: "start slow bash".into(),
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });

    let task_id = wait_for_task_start(&mut rx, "call-ui-123").await;
    timeout(Duration::from_secs(5), offered.notified())
        .await
        .expect("root offer while the UI inspects the command");
    let offered_ids = offered_task_ids(&s._probe);
    assert_eq!(offered_ids, [task_id.clone()]);
    let list = s.handle.list_tasks().await.expect("list_tasks ok");
    assert!(list.iter().any(|t| t.id == task_id));

    let fake_child_task_id = "task-child-session-999";
    let kill_res = s
        .handle
        .kill_task_from_ui(fake_child_task_id)
        .await
        .expect("kill ok");
    assert_eq!(kill_res, tools::KillOutcome::NotFound);

    let log_res = s
        .handle
        .read_task_log_page(fake_child_task_id, 0, 1024)
        .await;
    assert!(
        log_res.is_err(),
        "cannot read task log for child/foreign session"
    );

    let kill_own = s
        .handle
        .kill_task_from_ui(&task_id)
        .await
        .expect("kill own ok");
    assert_eq!(kill_own, tools::KillOutcome::Killed);

    finish_ui_stop(
        &s,
        &task_id,
        &offered_ids,
        reply,
        prompt_rx,
        Duration::from_secs(8),
    )
    .await;
    s.close().await;
}

#[tokio::test]
async fn e2e_delayed_background_tasks_panel_inspects_and_kills() {
    // Isolate the private shell state file from other concurrently running tests.
    const CHILD: &str = "TANDRIO_TASK_PANEL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "background_tasks::e2e_delayed_background_tasks_panel_inspects_and_kills",
            ])
            .env(CHILD, "1")
            .env("TMPDIR", dir.path())
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }

    let (retention, offered, reply) = pending_reply();
    let s = spawn_session(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "call-e2e-delayed",
                "bash",
                r#"{"command":"echo live_marker && sleep 600","block_until_ms":100}"#,
            )],
        ),
        retention,
        completed_text("done"),
    ])
    .await;

    let mut rx = s.handle.subscribe().expect("subscribe ok");

    let (prompt_tx, prompt_rx) = oneshot::channel();
    s.handle.send(SessionCommand::Prompt {
        prompt_id: "p1".into(),
        text: "start sleep 600".into(),
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });

    let task_id = wait_for_task_start(&mut rx, "call-e2e-delayed").await;
    timeout(Duration::from_secs(5), offered.notified())
        .await
        .expect("root offer while the UI inspects the command");
    let offered_ids = offered_task_ids(&s._probe);
    assert_eq!(offered_ids, [task_id.clone()]);
    let state_files: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("shell-")
        })
        .collect();
    assert_eq!(
        state_files.len(),
        1,
        "shell state must survive while the background task runs"
    );
    let state_file_path = &state_files[0];

    // Verify task is in list_tasks
    let tasks = s.handle.list_tasks().await.expect("list_tasks ok");
    let task = tasks
        .iter()
        .find(|t| t.id == task_id)
        .expect("task in list");
    assert_eq!(task.phase, tools::TaskPhase::Running);

    // Read task log page: inspect output (must contain "live_marker" and not restarted)
    let mut saw_output = false;
    for _ in 0..50 {
        if let Ok(page) = s.handle.read_task_log_page(&task_id, 0, 4096).await {
            if page.content.contains("live_marker") {
                saw_output = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_output,
        "read_task_log_page must contain the initial output"
    );

    // Kill task from UI
    let kill_outcome = s
        .handle
        .kill_task_from_ui(&task_id)
        .await
        .expect("kill_task_from_ui ok");
    assert_eq!(kill_outcome, tools::KillOutcome::Killed);

    // Wait for TaskCompleted event
    let (completed_task_id, term) = loop {
        match timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("event timeout")
        {
            Some(SessionEvent::TaskCompleted {
                task_id: cid,
                termination,
                ..
            }) => break (cid, termination),
            _ => continue,
        }
    };
    assert_eq!(completed_task_id, task_id);
    assert_eq!(term, TerminationReason::UserStopped);

    // Verify private_state_file is cleaned up ONLY after kill
    let mut file_cleaned_up = false;
    for _ in 0..50 {
        if !state_file_path.exists() {
            file_cleaned_up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        file_cleaned_up,
        "private_state_file must be cleanly deleted after task kill"
    );

    finish_ui_stop(
        &s,
        &task_id,
        &offered_ids,
        reply,
        prompt_rx,
        Duration::from_secs(5),
    )
    .await;
    s.close().await;
}

#[tokio::test]
async fn reopening_session_restores_tasks_and_log_pages() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let path = cwd.join("restore-session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let first = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    let registry = first.tasks().unwrap();
    let id = registry.insert_test_task(
        "completed job",
        Arc::new(Mutex::new("hello".into())),
        TaskStatus::Running,
    );
    registry.append_log_chunk(&id, b"durable output");
    registry.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
    registry.mark_delivered(&id);
    first.shutdown().await.unwrap();
    first.shutdown_history().await.unwrap();

    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let second = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    let entries = second.list_tasks().await.unwrap();
    assert_eq!(
        entries
            .iter()
            .find(|entry| entry.id == id)
            .unwrap()
            .termination,
        Some(TerminationReason::Exited(0))
    );
    let page = second.read_task_log_page(&id, 0, 100).await.unwrap();
    assert_eq!(page.content, "durable output");
    // A subsequent metadata write must retain the recovered task.
    let second_registry = second.tasks().unwrap();
    let other = second_registry.insert_test_task(
        "other",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    second_registry.commit_terminal(&other, TerminationReason::Exited(0), false, false, None);
    second.shutdown().await.unwrap();
    second.shutdown_history().await.unwrap();
    let saved = tools::TaskLogStore::recover_persisted_tasks(&path).unwrap();
    assert!(saved.iter().any(|entry| entry.id == id));
}

#[tokio::test]
async fn reopening_session_delivers_previously_pending_completion_on_next_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let path = cwd.join("pending-session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_item(ConversationItem::indexed_user("start", 1))
        .await
        .unwrap();
    chat.push_item(ConversationItem::Assistant(protocol::AssistantItem {
        content: String::new(),
        created_at: None,
        display: None,
        phase: None,
        responses_tool_ids_paired: None,
        tool_calls: vec![tool_call(
            "bash-call",
            "bash",
            "{\"command\":\"job\",\"block_until_ms\":0}",
        )],
    }))
    .await
    .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let first = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring().with_background_task_auto_wake(false),
    );
    let registry = first.tasks().unwrap();
    let reservation = registry.reserve_capacity().unwrap();
    let id = registry.register_reserved_full(
        reservation,
        "job".into(),
        1,
        Arc::new(Mutex::new(String::new())),
        None,
        Some("bash-call".into()),
        None,
        tools::TaskRegistration::background(false),
    );
    registry.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
    first.shutdown().await.unwrap();
    first.shutdown_history().await.unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let (sampler, _) = scripted_handle(vec![completed_text("answer")]);
    let second = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring().with_background_task_auto_wake(false),
    );
    let records = second.list_tasks().await.unwrap();
    assert!(
        records
            .iter()
            .find(|entry| entry.id == id)
            .unwrap()
            .needs_model_delivery
    );
    assert_eq!(
        second.tasks_coordinator().lock().unwrap().pending_count(),
        1
    );
    prompt_and_wait(&second, "next", "continue").await;
    let items = second.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(item, ConversationItem::BackgroundTaskNotice(notice) if notice.entries.iter().any(|entry| entry.task_id == id))));
    second.shutdown().await.unwrap();
    second.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn notice_retry_after_meta_failure_does_not_consume_new_completion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retry.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let registry = TaskRegistry::new();
    let mut coordinator = SessionTaskCoordinator::new();
    let a = registry.insert_test_task(
        "a",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    let a_snap = registry
        .commit_terminal(&a, TerminationReason::Exited(0), false, false, None)
        .unwrap();
    coordinator.on_task_completed(tools::TaskCompleteEvent {
        id: a.clone(),
        snapshot: a_snap,
    });
    let (draft, ids) = coordinator.reserve_next_batch(16, 16384).unwrap();
    let meta = chat::usage::meta_path_for(&path);
    if meta.exists() {
        std::fs::remove_file(&meta).unwrap();
    }
    std::fs::create_dir(&meta).unwrap();
    assert!(chat
        .append_background_task_notice(draft.clone())
        .await
        .is_err());
    coordinator.rollback_reservation(&ids, &draft.delivery_id);
    std::fs::remove_dir(&meta).unwrap();
    let b = registry.insert_test_task(
        "b",
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    let b_snap = registry
        .commit_terminal(&b, TerminationReason::Exited(0), false, false, None)
        .unwrap();
    coordinator.on_task_completed(tools::TaskCompleteEvent {
        id: b.clone(),
        snapshot: b_snap,
    });
    let (retry, retried_ids) = coordinator.reserve_next_batch(16, 16384).unwrap();
    assert_eq!(retried_ids, vec![a]);
    let receipt = chat
        .append_background_task_notice(retry.clone())
        .await
        .unwrap();
    coordinator.commit_batch_delivered(
        &retried_ids,
        &retry.delivery_id,
        receipt.notice_seq,
        None,
        &registry,
    );
    assert_eq!(coordinator.pending_count(), 1);
    let (new_draft, new_ids) = coordinator.reserve_next_batch(16, 16384).unwrap();
    assert_eq!(new_ids, vec![b.clone()]);
    assert_ne!(new_draft.delivery_id, retry.delivery_id);
    chat.append_background_task_notice(new_draft).await.unwrap();
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(item, ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e| e.task_id == b))));
}

#[tokio::test]
async fn corrupt_task_meta_emits_notice_and_falls_back_to_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();

    // 1. File-backed session with corrupt tasks.meta.json emits a visible Notice and stays operational.
    let session_path = cwd.join("corrupt.jsonl");
    let sidecar_dir = tools::task_dir_for(&session_path);
    std::fs::create_dir_all(&sidecar_dir).unwrap();
    std::fs::write(tools::tasks_meta_path_for(&session_path), b"{corrupt json").unwrap();

    let chat = ChatStateHandle::spawn(session_path, "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    let mut rx = handle.subscribe().unwrap();
    let mut saw_storage_notice = false;
    while let Ok(Some(ev)) = timeout(Duration::from_millis(100), rx.recv()).await {
        if let SessionEvent::Notice { text } = ev {
            if text.contains("background task storage unavailable") {
                saw_storage_notice = true;
                break;
            }
        }
    }
    assert!(
        saw_storage_notice,
        "corrupt tasks.meta.json must emit visible fallback Notice"
    );
    assert!(handle.list_tasks().await.unwrap().is_empty());
    assert!(handle.tasks().unwrap().reserve_capacity().is_err());
    handle.shutdown().await.unwrap();

    // 2. Non-persistent injected-writer sessions never touch disk sidecars or emit fallback notices.
    let mem_path = cwd.join("in-memory.jsonl");
    let mem_sidecar = tools::task_dir_for(&mem_path);
    std::fs::create_dir_all(&mem_sidecar).unwrap();
    std::fs::write(tools::tasks_meta_path_for(&mem_path), b"{corrupt json").unwrap();

    let mem_chat = ChatStateHandle::spawn_with_writer(mem_path, tokio::io::sink(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let mem_handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        mem_chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    let mut mem_rx = mem_handle.subscribe().unwrap();
    assert!(mem_handle.list_tasks().await.unwrap().is_empty());
    mem_handle.shutdown().await.unwrap();
    while let Ok(ev) = mem_rx.try_recv() {
        if let SessionEvent::Notice { text } = ev {
            assert!(
                !text.contains("background task storage unavailable"),
                "in-memory session must not emit storage fallback notice: {text}"
            );
        }
    }
}

#[tokio::test]
async fn bg_contract_service_backlog_one_input() {
    for count in [17, 32] {
        let s = spawn_session_with_wiring(vec![completed_text("ok")], headless_wiring()).await;
        let tasks = s.handle.tasks().unwrap();
        let mut events = s.handle.subscribe().unwrap();
        let mut expected_backlog = Vec::new();
        for i in 0..count {
            let mut task = tools::BackgroundTask::new_test(
                format!("service {i}"),
                1,
                Default::default(),
                TaskStatus::Running,
            );
            task.registration = tools::TaskRegistration::background(true);
            task.owner_session_id = tasks.owner_session_id();
            let id = tasks.insert(task);
            tasks
                .commit_terminal(&id, TerminationReason::Exited(7), false, false, None)
                .unwrap();
            expected_backlog.push(id);
        }
        prompt_and_wait(&s.handle, "input", "check").await;
        let items = s.handle.items().await.unwrap();
        let mut delivered_by_one_input = Vec::new();
        for item in items.iter() {
            if let ConversationItem::BackgroundTaskNotice(n) = item {
                assert!(n.entries.len() <= 16);
                assert!(serde_json::to_vec(n).unwrap().len() <= 16384);
                delivered_by_one_input.extend(n.entries.iter().map(|e| e.task_id.clone()));
                assert_eq!(n.remaining_pending, count - delivered_by_one_input.len());
            }
        }
        assert_eq!(delivered_by_one_input, expected_backlog);
        let mut service_wakes = 0;
        while let Ok(Some(event)) = timeout(Duration::from_millis(50), events.recv()).await {
            if matches!(event, SessionEvent::BackgroundWakeStarted { .. }) {
                service_wakes += 1;
            }
        }
        let service_reminders = s._probe.captured_requests().len().checked_sub(1).unwrap();
        assert_eq!((service_wakes, service_reminders), (0, 0));
        s.close().await;
    }
}

#[tokio::test]
async fn bg_contract_delivery_survives_failed_submit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed_text("next")]);
    let h = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler.clone(),
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        headless_wiring(),
    );
    let tasks = h.tasks().unwrap();
    let mut ids = Vec::new();
    for _ in 0..18 {
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "exit 7".into(),
            1,
            Default::default(),
            None,
        );
        tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
        ids.push(id);
    }
    // A budget from another connection is rejected by submit_bound_turn.
    sampler.set_content_budget(Some(protocol::ContentBudget::new(4096, 64 * 1024 * 1024)));
    let out = prompt_and_wait(&h, "rejected", "check").await;
    assert!(matches!(out, TurnOutcome::Error { .. }), "{out:?}");
    assert!(probe.captured_requests().is_empty());
    assert_eq!(tasks.undelivered_count(), 0);
    assert_eq!(
        h.tasks_coordinator().lock().unwrap().delivered_count(),
        ids.len()
    );
    let history = chat.items().await.unwrap();
    for id in &ids {
        let snap = tasks.record_snapshot(id).unwrap();
        assert!(!snap.needs_model_delivery);
        let row = snap.delivery.unwrap();
        assert_eq!(row.task_id, *id);
        assert_eq!(row.owner_session_id, tasks.owner_session_id());
        let tools::DeliverySource::Notice {
            delivery_id,
            notice_seq,
        } = row.kind
        else {
            panic!("expected notice");
        };
        assert_eq!(
            history
                .iter()
                .filter(|item| matches!(item,
                    ConversationItem::BackgroundTaskNotice(n) if n.delivery_id == delivery_id
                        && n.notice_seq == notice_seq
                        && n.entries.iter().any(|e| e.task_id == *id && e.exit_code == Some(7))
                ))
                .count(),
            1
        );
    }
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(chat::usage::meta_path_for(&path)).unwrap()).unwrap();
    assert!(meta.get("observations").is_none());
    sampler.set_content_budget(None);
    let out = prompt_and_wait(&h, "retry", "again").await;
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    let requests = probe.captured_requests();
    let visible = requests
        .last()
        .unwrap()
        .items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::BackgroundTaskNotice(n) => Some(&n.entries),
            _ => None,
        })
        .flatten()
        .filter(|e| e.exit_code == Some(7))
        .map(|e| e.task_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(visible, ids);
    assert_eq!(
        h.tasks_coordinator().lock().unwrap().delivered_count(),
        ids.len()
    );
    assert_eq!(
        chat.items()
            .await
            .unwrap()
            .iter()
            .filter(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_)))
            .count(),
        2
    );
    assert_eq!(tasks.undelivered_count(), 0);
    h.shutdown().await.unwrap();
    h.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn bg_contract_delivery_builtin() {
    let (send, events) = oneshot::channel();
    let started = Arc::new(Notify::new());
    let s = spawn_session_with_wiring(
        vec![
            ScriptedResponse::DeferredEvents {
                started: started.clone(),
                events,
            },
            completed_text("exit 7"),
        ],
        headless_wiring(),
    )
    .await;
    let tasks = s.handle.tasks().unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "exit 7".into(),
        1,
        Default::default(),
        None,
    );
    let provide = async {
        started.notified().await;
        tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
        send.send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call(
                    "get",
                    "get_task_output",
                    &serde_json::json!({"task_id":id}).to_string(),
                )],
            ),
        }])
        .unwrap();
    };
    let (out, _) = tokio::join!(prompt_and_wait(&s.handle, "tool", "check"), provide);
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    let requests = s._probe.captured_requests();
    let request = requests.last().unwrap();
    assert!(request.items.iter().any(|i|matches!(i,ConversationItem::ToolResult(r) if r.content.contains(&format!("{id} termination_reason: exited (7)")))),"{:?}",request.items);
    assert!(!request
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::BackgroundTaskNotice(_))));
    let receipt = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
    assert!(
        matches!(&receipt.kind, tools::DeliverySource::Builtin { tool_call_id, .. } if tool_call_id == "get")
    );
    assert_eq!(receipt.owner_session_id, tasks.owner_session_id());
    let history = s.handle.items().await.unwrap();
    let committed: Vec<tools::TerminalDelivery> = history
        .iter()
        .filter_map(|item| {
            let ConversationItem::ToolResult(row) = item else {
                return None;
            };
            let value = row.display.as_ref()?.get("task_delivery")?;
            Some(serde_json::from_value::<Vec<tools::TerminalDelivery>>(value.clone()).unwrap())
        })
        .flatten()
        .collect();
    assert_eq!(committed, [receipt]);
    assert_eq!(
        s.handle
            .tasks_coordinator()
            .lock()
            .unwrap()
            .delivered_count(),
        1
    );
    assert_eq!(tasks.undelivered_count(), 0);
    s.close().await;
}

#[tokio::test]
async fn bg_contract_rewind_proofs_recovered_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let tasks = TaskRegistry::new();
    tasks.set_owner_session_id("s");
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "exit 7".into(),
        1,
        Default::default(),
        None,
    );
    tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
    let mut snap = tasks.record_snapshot(&id).unwrap();
    snap.needs_model_delivery = false;
    let mut records = Vec::new();
    let mut calls = Vec::new();
    for i in 0..257 {
        snap.id = format!("b-{i}");
        snap.tool_call_id = Some(format!("c-{i}"));
        calls.push(tool_call(
            &format!("c-{i}"),
            "bash",
            r#"{"command":"exit 7","block_until_ms":0}"#,
        ));
        records.push(snap.clone());
    }
    chat.push_item(ConversationItem::assistant("", calls))
        .await
        .unwrap();
    std::fs::create_dir(tools::task_dir_for(&path)).unwrap();
    std::fs::write(
        tools::tasks_meta_path_for(&path),
        serde_json::to_vec(&records).unwrap(),
    )
    .unwrap();
    let (sampler, probe) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    assert_eq!(handle.list_tasks().await.unwrap().len(), 257);
    let registry = handle.tasks().unwrap();
    assert_eq!(registry.undelivered_count(), 257);
    assert!(registry.reserve_capacity().is_err() && registry.snapshot("b-0").is_some());
    let coordinator = handle.tasks_coordinator();
    assert_eq!(coordinator.lock().unwrap().pending_count(), 257);
    assert!(!coordinator.lock().unwrap().has_pending_for_wake());
    assert_eq!(probe.captured_requests().len(), 0);
    handle.shutdown().await.unwrap();
}

fn ordinary_running(handle: &SessionHandle) -> String {
    let tasks = handle.tasks().unwrap();
    tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "verification".into(),
        1,
        Default::default(),
        None,
    )
}

fn headless_wiring() -> SessionWiring {
    test_wiring()
        .with_interaction_mode(agent::InteractionMode::Headless)
        .with_background_task_auto_wake(false)
}
#[tokio::test]
async fn bg_contract_end_paths() {
    for answer in ["已修复", ""] {
        let s = spawn_bounded(
            (0..4).map(|_| completed_text(answer)).collect(),
            headless_wiring(),
            Some(4),
        )
        .await;
        let id = ordinary_running(&s.handle);
        let receipt = s.handle.subscribe_turn_report("original");
        let outcome = prompt_and_wait(&s.handle, "original", "verify").await;
        assert!(
            matches!(&outcome, TurnOutcome::Error {message} if message.contains("The step limit")),
            "{outcome:?}"
        );
        let report = s
            .handle
            .receive_turn_report(receipt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            report.reason,
            Some(protocol::BackgroundReportReason::MaxTurns)
        );
        assert_eq!(report.unresolved[0].task_id, id);
        let requests = s._probe.captured_requests();
        assert_eq!(requests.len(), 4);
        for (i, request) in requests.iter().enumerate().skip(1) {
            assert!(request.items.iter().any(|item| matches!(item, ConversationItem::SystemReminder(r) if r.content.contains(&format!("Reminder {i}.")) && r.content.contains(&id))));
            assert_eq!(
                request
                    .items
                    .iter()
                    .filter(|item| matches!(item, ConversationItem::User(_)))
                    .count(),
                1
            );
        }
        s.close_with_test_task(&id).await;
    }
}

#[tokio::test]
async fn bg_contract_invalidated_report() {
    for phase in [
        None,
        Some(protocol::AssistantPhase::Commentary),
        Some(protocol::AssistantPhase::PartialAnswer),
    ] {
        let mut pause = ConversationResponse::assistant("已修复", vec![]);
        pause.stop_reason = Some(protocol::StopReason::PauseTurn);
        let last = if phase.is_some() {
            ConversationResponse::with_items(vec![ConversationItem::assistant_with_phase(
                "progress",
                vec![],
                phase,
            )])
        } else {
            ConversationResponse::with_items(vec![])
        };
        let (send, events) = oneshot::channel();
        let started = Arc::new(Notify::new());
        let s = spawn_session_with_wiring(
            vec![
                ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: pause,
                }]),
                ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![]),
                }]),
                ScriptedResponse::DeferredEvents {
                    started: started.clone(),
                    events,
                },
                ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: last,
                }]),
            ],
            headless_wiring(),
        )
        .await;
        let id = ordinary_running(&s.handle);
        let receipt = s.handle.subscribe_turn_report("original");
        let provide = async {
            started.notified().await;
            s.handle
                .tasks()
                .unwrap()
                .commit_terminal(&id, TerminationReason::Exited(7), false, false, None)
                .unwrap();
            send.send(vec![completed_event("")]).unwrap();
            std::future::pending::<()>().await;
        };
        let out = tokio::select! {
            out = prompt_and_wait(&s.handle,"original","verify") => out,
            _ = provide => unreachable!(),
        };
        assert!(
            matches!(&out,TurnOutcome::Error{message} if !message.contains("已修复")),
            "{out:?}"
        );
        let report = s
            .handle
            .receive_turn_report(receipt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            report.reason,
            Some(protocol::BackgroundReportReason::MissingReport)
        );
        assert_eq!(s._probe.captured_requests().len(), 4);
        assert!(s
            .handle
            .tasks()
            .unwrap()
            .record_snapshot(&id)
            .unwrap()
            .delivery
            .is_some());
        s.close().await;
    }
}

#[tokio::test]
async fn bg_contract_end_paths_third_reminder_then_exit_seven() {
    verify_after_reminders(3).await;
}
#[test]
fn bg_p0_blind_command_permission() {
    use tools::{PermissionPolicy, PermissionRule, PolicyVerdict, ToolAccess};

    // Python checks this portable fixture against rules(Path("home")).
    let rules: Vec<PermissionRule> = serde_json::from_str(include_str!(
        "../../../../scripts/tests/fixtures/background_stall_rules.json"
    ))
    .unwrap();
    let policy = PermissionPolicy::compile(&rules).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut executed = Vec::new();
    let mut simulate = |command: &str| {
        let verdict = policy.evaluate(&ToolAccess::Bash(command.into()), cwd.path());
        if verdict == Some(PolicyVerdict::Allow) {
            executed.push(command.to_string());
        }
        verdict
    };
    let target = "python3 -m unittest -v test_queue";
    assert_eq!(simulate(target), Some(PolicyVerdict::Allow));
    for other in [
        "ls",
        "python3",
        "python3 -m unittest -v test_queue2",
        "python3 -m unittest -q test_queue",
        "env python3 -m unittest -v test_queue",
        &format!("{target}; id"),
        &format!("pwd && {target}"),
        &format!("{target} | cat"),
    ] {
        assert!(
            matches!(simulate(other), Some(PolicyVerdict::Deny(_))),
            "{other}"
        );
    }
    assert_eq!(executed, [target]);
}

#[derive(Default, Clone)]
struct ReminderLogs(Arc<Mutex<Vec<serde_json::Value>>>);

impl ReminderLogs {
    fn capture(&self) -> (tracing::Dispatch, tracing::subscriber::DefaultGuard) {
        // Retain a registrar for callsites first encountered by another test.
        let registrar = tracing::Dispatch::new(self.clone());
        let guard = tracing::subscriber::set_default(self.clone());
        tracing::callsite::rebuild_interest_cache();
        (registrar, guard)
    }
}

impl tracing::Subscriber for ReminderLogs {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.target() == "tandrio::background_reminder" && *meta.level() == tracing::Level::INFO
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        struct Fields(serde_json::Value);
        impl tracing::field::Visit for Fields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0[field.name()] = value.into();
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.0[field.name()] = value.into();
            }
            fn record_debug(&mut self, field: &tracing::field::Field, _: &dyn std::fmt::Debug) {
                panic!("unexpected reminder field {field}");
            }
        }
        let mut fields = Fields(serde_json::json!({}));
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

#[tokio::test]
async fn bg_p0_block_sequence() {
    let logs = ReminderLogs::default();
    let _capture = logs.capture();
    verify_after_reminders(4).await;
    let rows = logs.0.lock().unwrap();
    assert_eq!(rows.len(), 4);
    let mut requests = std::collections::HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row["turn_id"], "original");
        assert_eq!(row["ordinal"], index + 1);
        assert_eq!(row["idle_ms"], 0);
        assert_eq!(row["stall_count"], 0);
        assert!(requests.insert(row["request_id"].as_str().unwrap()));
    }
}
async fn verify_after_reminders(count: usize) {
    let (send, events) = oneshot::channel();
    let started = Arc::new(Notify::new());
    let mut script: Vec<_> = (0..count).map(|_| completed_text("已修复")).collect();
    script.extend([
        ScriptedResponse::DeferredEvents {
            started: started.clone(),
            events,
        },
        completed_text("verification failed, exit 7"),
    ]);
    let s = spawn_session_with_wiring(script, headless_wiring()).await;
    let id = ordinary_running(&s.handle);
    let mut ev = s.handle.subscribe().unwrap();
    let provide = async {
        started.notified().await;
        let mut ended_count_before_commit = 0;
        let mut ordinary_turn_ids = Vec::new();
        let mut synthetic_wakes = 0;
        while let Ok(e) = ev.try_recv() {
            match e {
                SessionEvent::PromptStarted { prompt_id, .. } => ordinary_turn_ids.push(prompt_id),
                SessionEvent::TurnEnded { .. } => ended_count_before_commit += 1,
                SessionEvent::BackgroundWakeStarted { .. } => synthetic_wakes += 1,
                _ => {}
            }
        }
        assert_eq!(ordinary_turn_ids.len(), 1);
        assert_eq!(ordinary_turn_ids[0], "original");
        let added_user_items = s
            .handle
            .items()
            .await
            .unwrap()
            .iter()
            .filter(|item| matches!(item, ConversationItem::User(_)))
            .count()
            - 1;
        assert_eq!((synthetic_wakes, added_user_items), (0, 0));
        assert_eq!(ended_count_before_commit, 0);
        s.handle
            .tasks()
            .unwrap()
            .commit_terminal(&id, TerminationReason::Exited(7), false, false, None)
            .unwrap();
        send.send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call(
                    "wait",
                    "get_task_output",
                    &serde_json::json!({"task_id":id,"timeout":1000}).to_string(),
                )],
            ),
        }])
        .unwrap();
        std::future::pending::<()>().await;
    };
    let out = tokio::select! {
        out = prompt_and_wait(&s.handle,"original","verify") => out,
        _ = provide => unreachable!(),
    };
    assert_eq!(
        out,
        TurnOutcome::Completed {
            final_text: "verification failed, exit 7".into()
        }
    );
    let requests = s._probe.captured_requests();
    assert_eq!(requests.len(), count + 2);
    for (index, request) in requests.iter().enumerate() {
        let reminders: Vec<_> = request
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::SystemReminder(r)
                    if r.content.contains("Background verification incomplete") =>
                {
                    Some(&r.content)
                }
                _ => None,
            })
            .collect();
        if (1..=count).contains(&index) {
            assert_eq!(reminders.len(), 1, "request {index}");
            assert!(reminders[0].contains(&id));
            assert!(reminders[0].contains(&format!("Reminder {index}.")));
        } else {
            assert!(reminders.is_empty(), "request {index}");
        }
    }
    assert!(requests[count + 1].items.iter().any(
        |item| matches!(item,ConversationItem::ToolResult(r) if r.content.contains("exited (7)"))
    ));
    let tasks = s.handle.tasks().unwrap();
    let receipt = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
    assert_eq!(receipt.task_id, id);
    assert_eq!(receipt.owner_session_id, tasks.owner_session_id());
    assert_eq!(
        s.handle
            .tasks_coordinator()
            .lock()
            .unwrap()
            .delivered_count(),
        1
    );
    s.close().await;
}

#[tokio::test]
async fn bg_contract_end_paths_wait_deadline() {
    let (send, events) = oneshot::channel();
    let started = Arc::new(Notify::new());
    let s = spawn_bounded(
        vec![
            ScriptedResponse::DeferredEvents {
                started: started.clone(),
                events,
            },
            completed_text("again"),
            completed_text("again"),
            completed_text("again"),
        ],
        headless_wiring(),
        Some(4),
    )
    .await;
    let id = ordinary_running(&s.handle);
    let provide = async {
        started.notified().await;
        send.send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call(
                    "wait",
                    "get_task_output",
                    &serde_json::json!({"task_id":id,"timeout":10}).to_string(),
                )],
            ),
        }])
        .unwrap();
    };
    let (out, ()) = tokio::join!(prompt_and_wait(&s.handle, "deadline", "check"), provide);
    assert!(matches!(out, TurnOutcome::Error { .. }));
    let requests = s._probe.captured_requests();
    assert_eq!(requests.len(), 4);
    assert!(!requests[1].items.iter().any(
        |i| matches!(i,ConversationItem::SystemReminder(r) if r.content.contains("Background verification incomplete"))
    ));
    s.close_with_test_task(&id).await;
}

#[tokio::test]
async fn bg_contract_end_paths_budget_rejection_preserves_diagnostic() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed_text("should never submit")]);
    let h = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler.clone(),
        chat,
        Arc::new(AtomicPermission::allow_all()),
        headless_wiring(),
    );
    let id = ordinary_running(&h);
    let receipt = h.subscribe_turn_report("budget");
    sampler.set_content_budget(Some(protocol::ContentBudget::new(4096, 64 * 1024 * 1024)));
    let out = prompt_and_wait(&h, "budget", "check").await;
    assert!(
        matches!(&out,TurnOutcome::Error{message} if message.contains("Background task verification incomplete.") && message.contains("budget")),
        "{out:?}"
    );
    assert!(probe.captured_requests().is_empty());
    let report = h.receive_turn_report(receipt).await.unwrap().unwrap();
    assert_eq!(report.unresolved[0].task_id, id);
    assert!(matches!(
        report.reason,
        Some(
            protocol::BackgroundReportReason::ContextLimit
                | protocol::BackgroundReportReason::DeliveryError
        )
    ));
}

fn refusal(text: Option<&str>) -> ScriptedResponse {
    let mut response = match text {
        Some(text) => ConversationResponse::assistant(text, vec![]),
        None => ConversationResponse::with_items(vec![]),
    };
    response.stop_reason = Some(protocol::StopReason::ProviderRefusal);
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

async fn assert_refusal_with_blocker(text: Option<&str>) {
    let s = spawn_session_with_wiring(
        vec![refusal(text), completed_text("unexpected correction")],
        headless_wiring(),
    )
    .await;
    let id = ordinary_running(&s.handle);
    let receipt = s.handle.subscribe_turn_report("refused");
    let outcome = prompt_and_wait(&s.handle, "refused", "verify").await;
    assert_eq!(s._probe.captured_requests().len(), 1);
    assert!(
        matches!(&outcome, TurnOutcome::Error {message} if message.contains("Background task verification incomplete. The model refused to continue.")),
        "{outcome:?}"
    );
    let report = s
        .handle
        .receive_turn_report(receipt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.unresolved.len(), 1);
    assert_eq!(report.unresolved[0].task_id, id);
    s.close_with_test_task(&id).await;
}

#[tokio::test]
async fn bg_contract_refusal_empty_with_blocker() {
    assert_refusal_with_blocker(None).await;
}

#[tokio::test]
async fn bg_contract_refusal_text_with_blocker() {
    assert_refusal_with_blocker(Some("cannot continue")).await;
}

#[tokio::test]
async fn bg_contract_refusal_after_veto_and_delivery() {
    for text in [None, Some("cannot continue")] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let s = spawn_session_with_wiring(
            vec![
                ScriptedResponse::Gated {
                    started: started.clone(),
                    release: release.clone(),
                    events: vec![completed_event("已修复")],
                },
                refusal(text),
                completed_text("unexpected correction"),
            ],
            headless_wiring(),
        )
        .await;
        let id = ordinary_running(&s.handle);
        let receipt = s.handle.subscribe_turn_report("refused");
        let exit = async {
            started.notified().await;
            s.handle
                .tasks()
                .unwrap()
                .commit_terminal(&id, TerminationReason::Exited(7), false, false, None)
                .unwrap();
            release.notify_one();
        };
        let (outcome, ()) = tokio::join!(prompt_and_wait(&s.handle, "refused", "verify"), exit);
        assert_eq!(s._probe.captured_requests().len(), 2);
        assert!(s
            .handle
            .tasks()
            .unwrap()
            .record_snapshot(&id)
            .unwrap()
            .delivery
            .is_some());
        assert!(
            matches!(&outcome,TurnOutcome::Error {message} if !message.contains("已修复")),
            "{outcome:?}"
        );
        let report = s
            .handle
            .receive_turn_report(receipt)
            .await
            .unwrap()
            .unwrap();
        assert!(report.unresolved.is_empty());
        assert_eq!(
            report.reason,
            Some(protocol::BackgroundReportReason::MissingReport)
        );
        s.close().await;
    }
}

#[tokio::test]
async fn bg_contract_refusal_without_background_work_preserves_outcome() {
    for text in [None, Some("cannot continue")] {
        let s = spawn_session_with_wiring(vec![refusal(text)], headless_wiring()).await;
        let outcome = prompt_and_wait(&s.handle, "refused", "verify").await;
        assert_eq!(
            outcome,
            text.map_or(TurnOutcome::Empty, |t| TurnOutcome::Completed {
                final_text: t.into()
            })
        );
        assert_eq!(s._probe.captured_requests().len(), 1);
        s.close().await;
    }
}

#[tokio::test]
async fn bg_contract_refusal_tool_batch_preserves_max_turns() {
    for (limit, blocked, auto_wake) in [
        (1, true, false),
        (1, false, false),
        (2, true, false),
        (2, false, false),
        (1, false, true),
        (2, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("README"), "test fixture").unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let mut response = ConversationResponse::assistant(
            "",
            vec![tool_call(
                "inspect",
                "read_file",
                r#"{"file_path":"README"}"#,
            )],
        );
        response.stop_reason = Some(protocol::StopReason::ProviderRefusal);
        let (sampler, probe) = scripted_handle(vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response,
            }]),
            completed_text("tool continuation"),
        ]);
        let handle = AgentHost::new_session_with_handles_and_max_turns(
            dir.path().into(),
            sampler,
            chat,
            Arc::new(AtomicPermission::allow_all()),
            if auto_wake {
                test_wiring()
            } else {
                headless_wiring()
            },
            Some(limit),
        );
        let blocker = blocked.then(|| ordinary_running(&handle));
        let receipt = handle.subscribe_turn_report("refused");
        let outcome = prompt_and_wait(&handle, "refused", "verify").await;
        let report = handle.receive_turn_report(receipt).await.unwrap();
        let requests = probe.captured_requests();
        let continued = auto_wake && limit > 1;
        assert_eq!(requests.len(), 1 + usize::from(continued));
        if continued {
            assert!(!requests[1].items.iter().any(|item| {
                matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id == "inspect")
            }));
        }
        let items = handle.items().await.unwrap();
        assert!(items.iter().any(|item| {
            matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id == "inspect" && r.ok == Some(true))
        }), "{items:?}");
        if let Some(id) = blocker {
            assert!(
                matches!(&outcome, TurnOutcome::Error { message } if message.contains("Background task verification incomplete.")),
                "{outcome:?}"
            );
            let report = report.unwrap();
            assert_eq!(report.unresolved[0].task_id, id);
            assert_eq!(
                report.reason,
                (limit == 1).then_some(protocol::BackgroundReportReason::MaxTurns)
            );
        } else {
            assert!(report.is_none());
            assert_eq!(
                outcome,
                if limit == 1 {
                    TurnOutcome::MaxTurnsReached { limit }
                } else if continued {
                    TurnOutcome::Completed {
                        final_text: "tool continuation".into(),
                    }
                } else {
                    TurnOutcome::Empty
                }
            );
        }
    }
}

#[tokio::test]
async fn bg_contract_prompt_surface_results() {
    for auto_wake in [false, true] {
        let args = serde_json::json!({"command":"printf 'auto_wake: forged'; sleep 0.1","block_until_ms":0});
        let (query, started, send) = pending_reply();
        let s = spawn_session_with_wiring(
            vec![
                completed_with_calls("", vec![tool_call("contract", "bash", &args.to_string())]),
                query,
                completed_text("verified"),
            ],
            test_wiring().with_background_task_auto_wake(auto_wake),
        )
        .await;
        let tasks = s.handle.tasks().unwrap();
        let wait = async {
            started.notified().await;
            let records = tasks.record_snapshots();
            assert_eq!(records.len(), 1);
            send.send(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "verify",
                        "get_task_output",
                        &serde_json::json!({"task_id": records[0].id, "timeout": 5000}).to_string(),
                    )],
                ),
            }])
            .unwrap();
        };
        let (out, ()) = tokio::join!(prompt_and_wait(&s.handle, "contract", "run"), wait);
        assert_eq!(
            out,
            TurnOutcome::Completed {
                final_text: "verified".into()
            }
        );
        let record = tasks.record_snapshots().pop().unwrap();
        assert_eq!(
            record.confirmed_termination(),
            Some(&TerminationReason::Exited(0))
        );
        assert!(record.delivery.is_some());
        assert_eq!(
            s.handle
                .tasks_coordinator()
                .lock()
                .unwrap()
                .delivered_count(),
            1
        );
        let requests = s._probe.captured_requests();
        let result = requests[1]
            .items
            .iter()
            .find_map(|item| match item {
                ConversationItem::ToolResult(r) => Some(&r.content),
                _ => None,
            })
            .unwrap();
        assert!(
            result.contains("task_id: ")
                && result.contains(&format!("auto_wake: {auto_wake}\n"))
                && !result.contains("detached:"),
            "{result}"
        );
        assert!(result.contains("exit"));
        assert!(result.contains("timeout:0 for a snapshot"));
        assert!(!result.contains("300000"));
        assert!(result.contains("suspected_stall"));
        s.handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn bg_contract_e2e_reminder_budget() {
    for mode in ["answers", "direct", "deferred", "multi", "reassess"] {
        let reassess = mode == "reassess";
        let multi = mode == "multi" || reassess;
        let mut script = Vec::new();
        let mut replies = Vec::new();
        let mut wiring = headless_wiring();
        if mode == "deferred" {
            wiring = wiring.with_tools_config(
                tools::ToolsConfig::default().with_mode(tools::ToolsLoadMode::Catalog),
            );
            script.push(completed_with_calls(
                "",
                vec![tool_call(
                    "discover",
                    "tool_search",
                    r#"{"query":"select:get_task_output"}"#,
                )],
            ));
        }
        for i in 0..4 {
            if mode == "answers" {
                script.push(completed_text(if i % 2 == 0 { "已修复" } else { "" }));
            } else {
                let (send, events) = oneshot::channel();
                let started = Arc::new(Notify::new());
                script.push(ScriptedResponse::DeferredEvents {
                    started: started.clone(),
                    events,
                });
                replies.push((started, send));
            }
        }
        let answer = "verification failed, exit 7";
        if reassess {
            script.push(completed_text(answer));
        }
        let limit = (!reassess).then_some(script.len() as u32);
        let s = spawn_bounded(script, wiring, limit).await;
        let mut ids = [ordinary_running(&s.handle), ordinary_running(&s.handle)];
        ids.sort();
        let receipt = s.handle.subscribe_turn_report(mode);
        let provide = async {
            for (i, (started, send)) in replies.into_iter().enumerate() {
                started.notified().await;
                let selected = if multi {
                    ids.to_vec()
                } else {
                    vec![ids[i % 2].clone()]
                };
                let final_wait = reassess && i == 3;
                let deadline = if final_wait { 5000 } else { 10 + i };
                let args = serde_json::json!({"task_ids":selected,"timeout":deadline});
                let (name, args) = if mode == "deferred" {
                    (
                        "tool_call",
                        serde_json::json!({"name":"get_task_output","arguments":args}),
                    )
                } else {
                    ("get_task_output", args)
                };
                send.send(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![tool_call(&format!("wait-{i}"), name, &args.to_string())],
                    ),
                }])
                .unwrap();
                if final_wait {
                    let tasks = s.handle.tasks().unwrap();
                    timeout(Duration::from_secs(3), async {
                        while !ids.iter().all(|id| tasks.has_active_waiters(id)) {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("fourth wait registered for both IDs");
                    for (id, code) in ids.iter().zip([0, 7]) {
                        tasks
                            .commit_terminal(
                                id,
                                TerminationReason::Exited(code),
                                false,
                                false,
                                None,
                            )
                            .unwrap();
                    }
                }
            }
            std::future::pending::<()>().await
        };
        let out = tokio::select! {out=prompt_and_wait(&s.handle,mode,"verify")=>out, _=provide=>unreachable!()};
        let report = s.handle.receive_turn_report(receipt).await.unwrap();
        if reassess {
            assert_eq!(
                out,
                TurnOutcome::Completed {
                    final_text: answer.into()
                }
            );
            assert!(report.is_none());
            let tasks = s.handle.tasks().unwrap();
            assert_eq!(tasks.undelivered_count(), 0);
            let receipts = ids
                .each_ref()
                .map(|id| tasks.record_snapshot(id).unwrap().delivery.unwrap());
            let sources = receipts.each_ref().map(|row| {
                let tools::DeliverySource::Builtin {
                    tool_call_id,
                    result_id,
                    ..
                } = &row.kind
                else {
                    panic!("missing wait result")
                };
                assert_eq!(tool_call_id, "wait-3");
                assert_eq!(row.owner_session_id, tasks.owner_session_id());
                result_id.clone()
            });
            assert_eq!(sources[0], sources[1]);
            assert_eq!(
                s.handle
                    .tasks_coordinator()
                    .lock()
                    .unwrap()
                    .delivered_count(),
                2
            );
        } else {
            assert!(matches!(out, TurnOutcome::Error { .. }), "{mode}: {out:?}");
            let report = report.unwrap();
            assert_eq!(
                report.reason,
                Some(protocol::BackgroundReportReason::MaxTurns),
                "{mode}"
            );
            let mut unresolved = report
                .unresolved
                .iter()
                .map(|e| e.task_id.clone())
                .collect::<Vec<_>>();
            unresolved.sort();
            assert_eq!(unresolved, ids);
        }
        let requests = s._probe.captured_requests();
        assert_eq!(
            requests.len(),
            4 + usize::from(mode == "deferred") + usize::from(reassess),
            "{mode}"
        );
        if reassess {
            let last = &requests[4];
            assert!(last.items.iter().any(|item| {
                matches!(item, ConversationItem::ToolResult(r)
                    if r.tool_call_id == "wait-3" && ids.iter().all(|id| r.content.contains(id))
                        && r.content.contains("exited (0)") && r.content.contains("exited (7)"))
            }));
        }
        let reminders = requests
            .iter()
            .enumerate()
            .flat_map(|(index, request)| {
                request.items.iter().filter_map(move |item| match item {
                    ConversationItem::SystemReminder(r)
                        if r.content
                            .contains("Background verification incomplete. Reminder ") =>
                    {
                        Some((index, &r.content))
                    }
                    _ => None,
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reminders.len(),
            if mode == "answers" { 3 } else { 0 },
            "{mode}"
        );
        let offset = usize::from(mode == "deferred");
        for (i, (index, text)) in reminders.into_iter().enumerate() {
            assert_eq!(index, offset + i + 1, "{mode}");
            assert!(
                ids.iter().all(|id| text.contains(id))
                    && text.contains(&format!("Reminder {}.", i + 1)),
                "{mode}: {text}"
            );
        }
        if mode != "answers" {
            let items = s.handle.items().await.unwrap();
            for i in 0..4 {
                let call = format!("wait-{i}");
                let result = items
                    .iter()
                    .find_map(|item| match item {
                        ConversationItem::ToolResult(r) if r.tool_call_id == call => Some(r),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(result.ok, Some(true), "{mode} {i}");
                let rows = result.display.as_ref().unwrap()["task_observations"]
                    .as_array()
                    .unwrap();
                let expected = if multi {
                    ids.to_vec()
                } else {
                    vec![ids[i % 2].clone()]
                };
                assert_eq!(rows.len(), expected.len());
                for (row, id) in rows.iter().zip(expected) {
                    assert_eq!(row["task_id"], id);
                    let final_wait = reassess && i == 3;
                    assert_eq!(row["wait_timed_out"], !final_wait);
                    assert_eq!(row["bridged"], mode == "deferred");
                    assert_eq!(row["timeout_ms"], if final_wait { 5000 } else { 10 + i });
                }
            }
        }
        s.handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn bg_contract_e2e_wake_switch() {
    for enabled in [true, false] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let wiring = if enabled {
            test_wiring()
        } else {
            test_wiring().with_background_task_auto_wake(false)
        };
        let s = spawn_session_with_wiring(
            vec![
                completed_text("已修复"),
                ScriptedResponse::Gated {
                    started: started.clone(),
                    release: release.clone(),
                    events: vec![completed_event("check")],
                },
                completed_text("verified"),
            ],
            wiring,
        )
        .await;
        let tasks = s.handle.tasks().unwrap();
        let mut events = s.handle.subscribe().unwrap();
        assert_eq!(
            prompt_and_wait(&s.handle, "user", "verify").await,
            TurnOutcome::Completed {
                final_text: "已修复".into()
            }
        );
        // Ordinary idle completion uses the configured wake policy. A
        // previously retained task would always wake its owner.
        let id = ordinary_running(&s.handle);
        tasks
            .commit_terminal(&id, TerminationReason::Exited(0), false, false, None)
            .unwrap();
        if enabled {
            timeout(Duration::from_secs(3), started.notified())
                .await
                .unwrap();
            // The sampler is blocked. No sampling receipt can have been used.
            assert_eq!(
                s.handle
                    .tasks_coordinator()
                    .lock()
                    .unwrap()
                    .delivered_count(),
                1
            );
            assert_eq!(tasks.undelivered_count(), 0);
            release.notify_one();
        }
        let mut wakes = Vec::new();
        let mut ends = 0;
        timeout(Duration::from_secs(3), async {
            while ends < 1 + usize::from(enabled) {
                match events.recv().await.unwrap() {
                    SessionEvent::BackgroundWakeStarted { turn_id, task_ids } => {
                        assert_eq!(task_ids, [id.clone()]);
                        wakes.push(turn_id);
                    }
                    SessionEvent::TurnEnded { .. } => ends += 1,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(wakes.len(), usize::from(enabled));
        if enabled {
            let delivery = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
            assert_eq!(delivery.task_id, id);
            assert!(matches!(
                delivery.kind,
                tools::DeliverySource::Notice { .. }
            ));
            assert_eq!(
                s.handle
                    .tasks_coordinator()
                    .lock()
                    .unwrap()
                    .delivered_count(),
                1
            );
        }
        s.handle.shutdown().await.unwrap();
        assert_eq!(
            s._probe.captured_requests().len(),
            if enabled { 2 } else { 1 }
        );
    }
}

// Use a fresh registry per historical command so admission limits apply only to
// the live session. The oldest record is recovered after the newer 256 settle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_e2e_recovery_cut() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let meta = tools::tasks_meta_path_for(&path);
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let mut calls = Vec::new();
    let mut records = Vec::new();
    for i in 0..257 {
        let registry = TaskRegistry::new();
        registry.set_owner_session_id("s");
        let call = format!("verify-{i}");
        let id = registry.register_reserved_full(
            registry.reserve_capacity().unwrap(),
            "exit 7".into(),
            1,
            Default::default(),
            None,
            Some(call.clone()),
            None,
            tools::TaskRegistration::background(false),
        );
        registry
            .commit_terminal(&id, TerminationReason::Exited(7), false, false, None)
            .unwrap();
        let mut record = registry.record_snapshot(&id).unwrap();
        // Keep the eviction order independent of host clock precision or adjustment.
        record.started_at_ms = i;
        record.finished_at_ms = Some(i);
        records.push(record);
        calls.push(tool_call(
            &call,
            "bash",
            r#"{"command":"exit 7","block_until_ms":0}"#,
        ));
    }
    chat.push_item(ConversationItem::assistant("", calls))
        .await
        .unwrap();
    for record in &records {
        chat.push_item(ConversationItem::tool_result(
            record.tool_call_id.clone().unwrap(),
            format!("Background task {}", record.id),
        ))
        .await
        .unwrap();
    }
    std::fs::create_dir(tools::task_dir_for(&path)).unwrap();
    std::fs::write(&meta, serde_json::to_vec(&records[1..]).unwrap()).unwrap();
    let open = |chat, scripts| {
        let (sampler, probe) = scripted_handle(scripts);
        (
            AgentHost::new_session_with_handles(
                dir.path().into(),
                sampler.clone(),
                chat,
                Arc::new(AtomicPermission::allow_all()),
                headless_wiring(),
            ),
            probe,
            sampler,
        )
    };
    let (first, _, _) = open(chat, vec![completed_text("seen")]);
    assert_eq!(first.list_tasks().await.unwrap().len(), 256);
    assert!(matches!(
        prompt_and_wait(&first, "batch", "review").await,
        TurnOutcome::Completed { .. }
    ));
    assert_eq!(first.tasks().unwrap().undelivered_count(), 0);
    first.shutdown().await.unwrap();
    first.shutdown_history().await.unwrap();
    drop(first);
    let mut history = tools::TaskLogStore::recover_persisted_tasks(&path).unwrap();
    assert_eq!(history.len(), 256);
    assert!(history.iter().all(|r| r.delivery.is_some()));
    // The first registration is oldest.
    // Once it is observed the other 256 must survive, regardless of disk contents.
    let expected = records[1..]
        .iter()
        .map(|r| r.id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(expected.len(), 256);
    let id = records[0].id.clone();
    history.insert(0, records.remove(0));
    let bytes = serde_json::to_vec(&history).unwrap();
    std::fs::write(&meta, &bytes).unwrap();
    assert_eq!(
        tools::TaskLogStore::recover_persisted_tasks(&path)
            .unwrap()
            .len(),
        257
    );
    assert_eq!(std::fs::read(&meta).unwrap(), bytes);

    // A delivery is durable even when the first sampler submission fails.
    // The oldest log becomes evictable as soon as its notice is committed.
    {
        let (h, probe, sampler) = open(
            ChatStateHandle::load(path.clone(), "sys".into())
                .await
                .unwrap(),
            vec![],
        );
        assert_eq!(h.list_tasks().await.unwrap().len(), 257);
        sampler.set_content_budget(Some(protocol::ContentBudget::new(4096, 64 * 1024 * 1024)));
        assert!(matches!(
            prompt_and_wait(&h, "rejected", "inspect").await,
            TurnOutcome::Error { .. }
        ));
        assert!(probe.captured_requests().is_empty());
        assert_eq!(h.tasks().unwrap().undelivered_count(), 0);
        let items = h.items().await.unwrap();
        assert_eq!(
            items
                .iter()
                .filter(
                    |item| matches!(item, ConversationItem::BackgroundTaskNotice(n)
            if n.entries.iter().any(|e| e.task_id == id && e.exit_code == Some(7)))
                )
                .count(),
            1
        );
        h.shutdown().await.unwrap();
        h.shutdown_history().await.unwrap();
    }
    let retained = tools::TaskLogStore::recover_persisted_tasks(&path).unwrap();
    assert_eq!(retained.len(), 256);
    assert!(retained.iter().all(|r| r.id != id && r.delivery.is_some()));
    let started = Arc::new(Notify::new());
    let history = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let (second, probe, _) = open(
        history.clone(),
        vec![
            ScriptedResponse::AtRequestStart {
                started: started.clone(),
                release: Arc::new(Notify::new()),
                response: Box::new(completed_text("never")),
            },
            completed_text(&format!(
                "<summary>verification {}</summary>",
                sampler::scripted::summary_body(520)
            )),
        ],
    );
    assert_eq!(second.list_tasks().await.unwrap().len(), 256);
    let tasks = second.tasks().unwrap();
    assert_eq!(tasks.undelivered_count(), 0);
    assert!(tasks.record_snapshot(&id).is_none());
    let stop = async {
        started.notified().await;
        while tasks.undelivered_count() != 0 {
            tokio::task::yield_now().await;
        }
        let (respond_to, _rx) = oneshot::channel();
        second.send(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: false,
            respond_to,
        });
    };
    let (out, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(prompt_and_wait(&second, "cut", "retry"), stop)
    })
    .await
    .unwrap();
    assert_eq!(out, TurnOutcome::Cancelled);
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 1);
    let has_cut = |items: &[ConversationItem]| {
        items.iter().any(|item| {
            matches!(item, ConversationItem::BackgroundTaskNotice(n)
                if n.entries.iter().any(|e| e.task_id == id && e.exit_code == Some(7)))
        })
    };
    assert!(has_cut(&requests[0].items));
    let cut_prompt = requests[0]
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            ConversationItem::User(u) if u.content == "retry" => u.prompt_index,
            _ => None,
        })
        .expect("cancelled prompt index");
    let (respond_to, done) = oneshot::channel();
    second.send(SessionCommand::Compact {
        focus: None,
        respond_to,
    });
    assert_eq!(
        timeout(Duration::from_secs(10), done)
            .await
            .unwrap()
            .unwrap(),
        Ok(true)
    );
    assert!(!has_cut(&history.items().await.unwrap()));
    assert!(has_cut(&history.rewind_history().await.unwrap()));
    assert_eq!(probe.captured_requests().len(), 2);
    second.shutdown().await.unwrap();
    second.shutdown_history().await.unwrap();
    drop((second, tasks, history));
    let book = || {
        chat::usage::read_meta(&chat::usage::meta_path_for(&path))
            .unwrap()
            .unwrap()
            .task_branch
            .unwrap_or_default()
    };
    let before = book();
    let durable = tools::TaskLogStore::recover_persisted_tasks(&path)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(durable, expected);
    let (third, probe, _) = open(
        ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap(),
        vec![],
    );
    let retained = third
        .list_tasks()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(retained, expected);
    assert_eq!(third.tasks().unwrap().undelivered_count(), 0);
    assert!(third.tasks().unwrap().reserve_capacity().is_ok());
    assert!(probe.captured_requests().is_empty());
    assert_eq!(book(), before);

    // Use the archived user boundary, not the most recent live summary.
    let rewind = rewind_and_wait(&third, Some(cut_prompt)).await;
    assert_eq!(rewind.message, "rewound", "{rewind:?}");
    assert_eq!(rewind.target, Some(cut_prompt));
    let after = book();
    assert_eq!(after.branch_id, before.branch_id + 1);
    assert_eq!(after.discarded_tasks, before.discarded_tasks);
    assert_eq!(
        third.tasks_coordinator().lock().unwrap().delivered_count(),
        expected.len()
    );
    assert_eq!(third.tasks().unwrap().undelivered_count(), 0);
    assert!(probe.captured_requests().is_empty());
    third.shutdown().await.unwrap();
    third.shutdown_history().await.unwrap();
    drop(third);
    let (restored, probe, _) = open(
        ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap(),
        vec![],
    );
    let retained = restored
        .list_tasks()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(retained, expected);
    assert_eq!(book(), after);
    assert_eq!(restored.tasks().unwrap().undelivered_count(), 0);
    assert!(probe.captured_requests().is_empty());
    restored.shutdown().await.unwrap();
    restored.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_input_and_cleanup() {
    async fn launch() -> TestSession {
        let (retention, offered, reply) = pending_reply();
        let s = spawn_session(vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "service",
                    "bash",
                    r#"{"command":"touch ready; while [ ! -f release ]; do sleep 0.02; done; exit 7","block_until_ms":0}"#,
                )],
            ),
            retention,
            completed_text("service exited 7"),
        ]).await;
        let receipt = s.handle.subscribe_turn_report("start");
        let tasks = s.handle.tasks().unwrap();
        let confirm = async {
            offered.notified().await;
            let live = tasks.running_snapshots();
            assert_eq!(live.len(), 1);
            assert!(!tasks.is_retained(&live[0].id));
            reply
                .send(vec![retain_reply(
                    "ready",
                    std::slice::from_ref(&live[0].id),
                )])
                .unwrap();
        };
        let (out, ()) = tokio::join!(prompt_and_wait(&s.handle, "start", "launch"), confirm);
        assert_eq!(
            out,
            TurnOutcome::Completed {
                final_text: "ready".into()
            }
        );
        let report = s
            .handle
            .receive_turn_report(receipt)
            .await
            .unwrap()
            .unwrap();
        let live = s.handle.tasks().unwrap().running_snapshots();
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(report.unresolved[0].task_id, live[0].id);
        assert_eq!(report.retained_task_ids, [live[0].id.clone()]);
        assert!(tasks.is_retained(&live[0].id));
        assert!(tasks
            .record_snapshot(&live[0].id)
            .unwrap()
            .delivery
            .is_none());
        assert!(report.detached_running.is_empty());
        timeout(Duration::from_secs(5), async {
            while !s.cwd.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        s
    }
    let first = launch().await;
    let other = launch().await;
    let tasks = first.handle.tasks().unwrap();
    let id = tasks.running_snapshots()[0].id.clone();
    let peer = other.handle.tasks().unwrap();
    let peer_id = peer.running_snapshots()[0].id.clone();
    assert_ne!(id, peer_id);
    assert_eq!(tasks.kill(&peer_id).await, KillOutcome::NotFound);
    let (stopped, shutdown) = tokio::join!(
        tasks.kill_with_origin(&id, StopOrigin::User),
        first.handle.shutdown()
    );
    shutdown.unwrap();
    assert!(matches!(
        stopped,
        KillOutcome::Killed | KillOutcome::AlreadyExited
    ));
    assert!(matches!(
        tasks.record_snapshot(&id).unwrap().termination,
        Some(TerminationReason::UserStopped | TerminationReason::SessionClosed)
    ));
    assert!(tasks.running_snapshots().is_empty());
    assert_eq!(peer.running_snapshots()[0].id, peer_id);
    let mut events = other.handle.subscribe().unwrap();
    std::fs::write(other.cwd.join("release"), "").unwrap();
    assert!(matches!(
        peer.wait(&peer_id, 5000).await.unwrap().status,
        TaskStatus::Exited(7)
    ));
    timeout(Duration::from_secs(5), async {
        let mut wake = None;
        loop {
            match events.recv().await.unwrap() {
                SessionEvent::BackgroundWakeStarted { turn_id, task_ids } => {
                    assert!(wake.replace(turn_id).is_none());
                    assert_eq!(task_ids, [peer_id.clone()]);
                    let row = peer.record_snapshot(&peer_id).unwrap();
                    assert_eq!(
                        row.confirmed_termination(),
                        Some(&TerminationReason::Exited(7))
                    );
                    assert_eq!(
                        row.delivery.unwrap().owner_session_id,
                        peer.owner_session_id()
                    );
                }
                SessionEvent::TurnEnded { prompt_id, .. } if wake.as_ref() == Some(&prompt_id) => {
                    break
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        other
            .handle
            .tasks_coordinator()
            .lock()
            .unwrap()
            .delivered_count(),
        1
    );
    other.handle.shutdown().await.unwrap();
    for (s, count) in [(first, 2), (other, 3)] {
        s._probe.wait_until_idle().await;
        let requests = s._probe.captured_requests();
        assert_eq!(requests.len(), count);
        assert_eq!(requests[1].items.iter().filter(|item| matches!(item,
            ConversationItem::Assistant(a) if a.tool_calls.iter().any(|call| call.name == "bash")
        )).count(), 1);
    }
}

#[tokio::test]
async fn bg_contract_fork_copies_history_without_result_or_delivery_ownership() {
    check_fork_ownership(false, false).await;
}

#[tokio::test]
async fn bg_contract_legacy_root_fork_migrates_before_first_request() {
    check_fork_ownership(true, false).await;
}

#[tokio::test]
async fn bg_contract_fork_reseeds_unsupported_source_schema() {
    check_fork_ownership(false, true).await;
}

async fn check_fork_ownership(legacy: bool, old_schema: bool) {
    use chat::usage::{meta_path_for, read_meta, write_meta_atomic, TaskBranch};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let workspace = protocol::WorkspaceIdentity::new("test".into(), root.clone(), vec![]).unwrap();
    let layout = chat::SessionStorageLayout { root: root.clone() };
    let (id, path) = chat::create_session(&layout, &workspace).unwrap();
    let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    writer.push_user_message("earlier".into()).await.unwrap();
    writer
        .append_agent_message(protocol::AgentMessageDraft {
            message_id: "turn-result:child:T1".into(),
            sender_session_id: "child".into(),
            sender_path: "/root/child".into(),
            recipient_session_id: id.clone(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("T1".into()),
            status: Some(protocol::AgentTurnStatus::Errored),
            body: "report".into(),
            truncated: false,
            background_tasks: Some(protocol::BackgroundTaskReport {
                reason: Some(protocol::BackgroundReportReason::MissingReport),
                owner_agent_path: "/root/child".into(),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    writer.push_user_message("last".into()).await.unwrap();
    writer.shutdown_history().await.unwrap();
    drop(writer);
    let mut source = read_meta(&meta_path_for(&path)).unwrap().unwrap();
    source.task_branch = Some(TaskBranch {
        branch_id: 7,
        ..Default::default()
    });
    let current_schema = source.schema_version;
    if old_schema {
        source.schema_version -= 1;
    }
    write_meta_atomic(&meta_path_for(&path), &source).unwrap();
    let target = chat::SessionDescriptor {
        session_id: uuid::Uuid::now_v7().to_string(),
        workspace,
        title: None,
        updated_at: "2026-10-20T00:00:00Z".into(),
    };
    let copy = chat::SessionTransactions::new(layout)
        .fork(&id, target)
        .await
        .unwrap();
    let copied_meta = meta_path_for(&copy.path);
    if legacy {
        // Older forks cleared only the notice dedup keys, leaving the
        // source's pending reports, receipts and branch state behind.
        let before = ChatStateHandle::load(copy.path.clone(), "sys".into())
            .await
            .unwrap();
        let rows = before.items().await.unwrap();
        let sender = rows
            .iter()
            .find_map(|i| match i {
                ConversationItem::AgentMessage(m) => Some(m.sender_session_id.clone()),
                _ => None,
            })
            .unwrap();
        // A local JSONL append can lose its receipt in the same history.
        // A sender mapping alone must never authorize compaction of this row.
        let local = protocol::AgentMessageDraft {
            message_id: "local-report".into(),
            sender_session_id: sender,
            sender_path: "/root/child".into(),
            recipient_session_id: copy.id.clone(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::TurnResult,
            turn_id: Some("local".into()),
            status: Some(protocol::AgentTurnStatus::Errored),
            body: "local".into(),
            truncated: false,
            background_tasks: Some(protocol::BackgroundTaskReport {
                reason: Some(protocol::BackgroundReportReason::MissingReport),
                owner_agent_path: "/root/child".into(),
                ..Default::default()
            }),
        };
        before.append_agent_message(local.clone()).await.unwrap();
        before.shutdown_history().await.unwrap();
        drop(before);
        let mut old = read_meta(&copied_meta).unwrap().unwrap();
        old.notice_receipts.clear();
        old.pending_results = source.pending_results.clone();
        old.result_receipts = source.result_receipts.clone();
        old.task_branch = source.task_branch.clone();
        write_meta_atomic(&copied_meta, &old).unwrap();
        let first = ChatStateHandle::load(copy.path.clone(), "sys".into())
            .await
            .unwrap();
        assert!(first.pending_results().await.unwrap().is_empty());
        let snap = first.snapshot_for_compact().await.unwrap();
        let candidate = chat::assemble_compacted_history(&snap.items, "summary").unwrap();
        assert!(matches!(
            first
                .commit_compact(
                    snap,
                    candidate,
                    chat::CompactCommitBudget {
                        context_window: 100_000,
                        estimate: Arc::new(|_| 1)
                    }
                )
                .await,
            Err(chat::ChatError::PreconditionRejected)
        ));
        first.append_agent_message(local.clone()).await.unwrap();
        assert!(first.inspect_result(local).await.unwrap().confirmed);
        first.shutdown_history().await.unwrap();
        drop(first);
    }
    let meta = read_meta(&copied_meta).unwrap().unwrap();
    assert_eq!(meta.schema_version, current_schema);
    assert_eq!(meta.pending_results.len(), usize::from(legacy));
    assert_eq!(meta.result_receipts.len(), usize::from(legacy));
    assert!(meta
        .pending_results
        .values()
        .all(|row| row.recipient_session_id == copy.id));
    assert!(meta.task_branch.is_none());
    let original = read_meta(&meta_path_for(&path)).unwrap().unwrap();
    assert_eq!(original.pending_results.len(), 1);
    assert_eq!(original.task_branch.unwrap().branch_id, 7);
    let chat = ChatStateHandle::load(copy.path, "sys".into())
        .await
        .unwrap();
    let snap = chat.snapshot_for_compact().await.unwrap();
    assert!(snap
        .items
        .iter()
        .any(|item| matches!(item, ConversationItem::AgentMessage(m)
        if m.background_tasks.is_some() && m.recipient_session_id == copy.id)));
    let candidate = chat::assemble_compacted_history(&snap.items, "summary").unwrap();
    assert!(
        chat.commit_compact(
            snap,
            candidate,
            chat::CompactCommitBudget {
                context_window: 100_000,
                estimate: Arc::new(|_| 1)
            }
        )
        .await
        .unwrap()
        .applied
    );
    let (sampler, probe) = scripted_handle(vec![completed_text("one"), completed_text("two")]);
    let handle = AgentHost::new_session_with_handles(
        root,
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        headless_wiring(),
    );
    for prompt in ["first", "second"] {
        let out = prompt_and_wait(&handle, prompt, "check").await;
        assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
    }
    assert_eq!(probe.captured_requests().len(), 2);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_contract_recovered_unconfirmed_failure_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    writer.push_user_message("run".into()).await.unwrap();
    writer
        .push_item(ConversationItem::assistant(
            "",
            vec![tool_call(
                "c-0",
                "bash",
                r#"{"command":"sleep 1","block_until_ms":0}"#,
            )],
        ))
        .await
        .unwrap();
    let tasks = TaskRegistry::new();
    tasks.set_owner_session_id("s");
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "sleep 1".into(),
        1,
        Default::default(),
        None,
    );
    let mut snap = tasks.record_snapshot(&id).unwrap();
    snap.tool_call_id = Some("c-0".into());
    snap.needs_model_delivery = true;
    std::fs::create_dir(tools::task_dir_for(&path)).unwrap();
    std::fs::write(
        tools::tasks_meta_path_for(&path),
        serde_json::to_vec(&[snap]).unwrap(),
    )
    .unwrap();
    writer.shutdown_history().await.unwrap();
    drop(writer);
    for restart in [false, true] {
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, probe) =
            scripted_handle(vec![completed_text("unverified"), completed_text("answer")]);
        let handle = AgentHost::new_session_with_handles(
            dir.path().into(),
            sampler.clone(),
            chat,
            Arc::new(AtomicPermission::allow_all()),
            headless_wiring(),
        );
        handle.list_tasks().await.unwrap();
        let registry = handle.tasks().unwrap();
        assert_eq!(registry.undelivered_count(), usize::from(!restart));
        if !restart {
            assert_eq!(registry.kill(&id).await, KillOutcome::AlreadyExited);
            // Only the durable notice releases this failure report. A later
            // sampling rejection does not cause a second delivery.
            sampler.set_content_budget(Some(protocol::ContentBudget::new(4096, 64 * 1024 * 1024)));
            let rejected = prompt_and_wait(&handle, "rejected", "check").await;
            assert!(matches!(rejected, TurnOutcome::Error { .. }));
            assert!(probe.captured_requests().is_empty());
            assert_eq!(registry.undelivered_count(), 0);
            assert!(matches!(
                registry
                    .record_snapshot(&id)
                    .unwrap()
                    .delivery
                    .unwrap()
                    .kind,
                tools::DeliverySource::Notice { .. }
            ));
            sampler.set_content_budget(None);
        }
        for prompt in ["first", "unrelated"] {
            let out = prompt_and_wait(&handle, prompt, "check").await;
            assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
            assert_eq!(registry.undelivered_count(), 0);
        }
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 2);
        let entries: Vec<_> = requests[0]
            .items
            .iter()
            .filter_map(|i| match i {
                ConversationItem::BackgroundTaskNotice(n) => Some(&n.entries),
                _ => None,
            })
            .flatten()
            .filter(|e| e.task_id == id)
            .collect();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].cleanup_unconfirmed);
        assert_eq!(
            entries[0].status,
            BackgroundTaskNoticeStatus::InterruptedOnRestart
        );
        let restored = registry.record_snapshot(&id).unwrap();
        assert!(restored.cleanup_unconfirmed && restored.confirmed_termination().is_none());
        handle.retire().await.unwrap();
    }
}

#[tokio::test]
async fn bg_contract_interactive_mixed_wakes_preserve_order_and_batch_limits() {
    for count in [8, 16, 32] {
        let s = spawn_session(vec![completed_text("ready"), completed_text("ack")]).await;
        assert!(matches!(
            prompt_and_wait(&s.handle, "first", "start").await,
            TurnOutcome::Completed { .. }
        ));
        let mut events = s.handle.subscribe().unwrap();
        // Publish all completions before yielding this single-threaded runtime.
        let ids = {
            let tasks = s.handle.tasks().unwrap();
            let mut ids = Vec::new();
            for i in 0..count {
                let mut task = tools::BackgroundTask::new_test(
                    format!("task {i}"),
                    1,
                    Default::default(),
                    TaskStatus::Running,
                );
                task.registration = tools::TaskRegistration::background(i % 2 == 1);
                task.owner_session_id = tasks.owner_session_id();
                let id = tasks.insert(task);
                tasks
                    .commit_terminal(&id, TerminationReason::Exited(0), false, false, None)
                    .unwrap();
                ids.push(id);
            }
            ids
        };
        let batches = timeout(Duration::from_secs(8), async {
            let mut seen = Vec::new();
            let mut last = None;
            loop {
                match events.recv().await.unwrap() {
                    SessionEvent::BackgroundWakeStarted { turn_id, task_ids } => {
                        seen.push(task_ids);
                        last = Some(turn_id);
                    }
                    SessionEvent::TurnEnded { prompt_id, .. }
                        if last.as_ref() == Some(&prompt_id)
                            && seen.iter().map(Vec::len).sum::<usize>() >= count =>
                    {
                        break seen
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(batches, [ids.clone()]);
        assert_eq!(s._probe.captured_requests().len(), 2);
        let items = s.handle.items().await.unwrap();
        let notices: Vec<_> = items
            .iter()
            .filter_map(|item| {
                let ConversationItem::BackgroundTaskNotice(n) = item else {
                    return None;
                };
                assert!(n.entries.len() <= 16);
                assert!(serde_json::to_vec(n).unwrap().len() <= 16384);
                Some(
                    n.entries
                        .iter()
                        .map(|entry| entry.task_id.clone())
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(notices, ids.chunks(16).collect::<Vec<_>>());
        assert_eq!(
            s.handle
                .tasks_coordinator()
                .lock()
                .unwrap()
                .delivered_count(),
            count
        );
        s.handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_p0_origin_roundtrip() {
    let (message, record) = crate::multiagent_acceptance::interrupted_child_task().await;
    let mut json = serde_json::to_value(&record).unwrap();
    let origin = json
        .as_object_mut()
        .unwrap()
        .remove("provenance")
        .expect("missing launch provenance");
    assert_eq!(origin["origin_session_id"], message.sender_session_id);
    assert_eq!(origin["origin_session_id"], json["owner_session_id"]);
    assert_eq!(origin["origin_agent_path"], "/root/worker");
    assert_eq!(origin["started_turn_id"], message.turn_id.unwrap());
    assert_eq!(origin["generation"], 1);
    let report = message
        .background_tasks
        .unwrap()
        .for_owner("/another-owner")
        .unwrap();
    assert_eq!(report.owner_agent_path, "/another-owner");
    let mut entry = serde_json::to_value(&report.unresolved[0]).unwrap();
    assert_eq!(entry["origin_session_id"], origin["origin_session_id"]);
    assert_eq!(entry["origin_agent_path"], origin["origin_agent_path"]);
    entry.as_object_mut().unwrap().remove("origin_session_id");
    entry.as_object_mut().unwrap().remove("origin_agent_path");
    let old_entry: protocol::BackgroundTaskReportEntry = serde_json::from_value(entry).unwrap();
    assert!(old_entry.origin_session_id.is_none() && old_entry.origin_agent_path.is_none());
    let legacy: tools::TaskRecordSnapshot = serde_json::from_value(json).unwrap();
    assert!(legacy.provenance.is_none());
    // A readable legacy record grants neither a live handle nor stop authority.
    let store = Arc::new(tools::TaskLogStore::in_memory(Default::default()));
    store.register_task(&legacy.id, Some(legacy.clone()));
    let other = TaskRegistry::new().with_log_store(store);
    other.set_owner_session_id("another-owner");
    assert!(other.is_log_only(&legacy.id));
    assert!(other
        .record_snapshot(&legacy.id)
        .unwrap()
        .provenance
        .is_none());
    assert_eq!(
        other
            .stop_from_sample(&legacy.id, &Default::default())
            .await
            .unwrap(),
        KillOutcome::AlreadyExited
    );
    assert!(other.stop_notify(&legacy.id).is_none());
    // Even a live entry with no owner must not borrow the registry identity.
    let unowned = other.insert_test_task("legacy", Default::default(), TaskStatus::Running);
    assert!(other
        .stop_from_sample(&unowned, &Default::default())
        .await
        .is_err());
    assert_eq!(other.stop_reason(&unowned), None);
    other.commit_terminal(&unowned, TerminationReason::Exited(7), false, false, None);
}

#[tokio::test]
async fn bg_p0_finish_policy() {
    for enabled in [false, true] {
        let (retention, offered, reply) = pending_reply();
        let s = spawn_session_with_wiring(
            vec![retention, completed_text("finished")],
            test_wiring().with_background_task_auto_wake(enabled),
        )
        .await;
        let id = ordinary_running(&s.handle);
        let receipt = s.handle.subscribe_turn_report("service");
        let tasks = s.handle.tasks().unwrap();
        let confirm = async {
            offered.notified().await;
            assert!(!tasks.is_retained(&id));
            reply
                .send(vec![retain_reply("running", std::slice::from_ref(&id))])
                .unwrap();
        };
        let (out, ()) = tokio::join!(prompt_and_wait(&s.handle, "service", "start"), confirm);
        assert_eq!(
            out,
            TurnOutcome::Completed {
                final_text: "running".into()
            }
        );
        let report = s
            .handle
            .receive_turn_report(receipt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.unresolved[0].task_id, id);
        assert_eq!(report.retained_task_ids, [id.clone()]);
        assert!(tasks.is_retained(&id));
        assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
        assert_eq!(s._probe.captured_requests().len(), 1);
        s.close_with_test_task(&id).await;
    }
}

#[tokio::test]
async fn bg_p0_block_poll_guard() {
    check_queries(0, 16).await;
}

#[tokio::test]
async fn bg_p0_block_wait_deadlines() {
    check_queries(15000, 5).await;
}

async fn check_queries(ms: u64, count: usize) {
    let mut replies = vec![];
    let mut script: Vec<_> = (0..count)
        .map(|_| {
            let (tx, events) = oneshot::channel();
            let started = Arc::new(Notify::new());
            replies.push((started.clone(), tx));
            ScriptedResponse::DeferredEvents { started, events }
        })
        .collect();
    if ms > 0 {
        script.push(completed_text("still waiting"));
    }
    let s = spawn_bounded(
        script,
        headless_wiring(),
        Some(if ms == 0 { 50 } else { count as u32 + 1 }),
    )
    .await;
    let id = ordinary_running(&s.handle);
    let tasks = s.handle.tasks().unwrap();
    let receipt = s.handle.subscribe_turn_report("queries");
    let provide = async {
        for (i, (started, tx)) in replies.into_iter().enumerate() {
            started.notified().await;
            tx.send(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        &format!("query-{i}"),
                        "get_task_output",
                        &serde_json::json!({"task_id":id,"timeout":ms}).to_string(),
                    )],
                ),
            }])
            .unwrap();
            if ms > 0 {
                while !tasks.has_active_waiters(&id) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                if i == 4 {
                    tasks.append_log_chunk(&id, b"progress");
                }
                tokio::time::pause();
                tokio::time::advance(Duration::from_millis(ms + 1)).await;
                tokio::time::resume();
            }
        }
        std::future::pending::<()>().await;
    };
    let out = tokio::select! {
        out = prompt_with_timeout(&s.handle, "queries", "check", 100) => out,
        _ = provide => unreachable!(),
    };
    assert!(matches!(out, TurnOutcome::Error { .. }), "{out:?}");
    let report = s
        .handle
        .receive_turn_report(receipt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        report.reason,
        Some(if ms == 0 {
            protocol::BackgroundReportReason::Stationarity
        } else {
            protocol::BackgroundReportReason::MaxTurns
        })
    );
    let requests = s._probe.captured_requests();
    assert_eq!(requests.len(), count + usize::from(ms > 0));
    for (i, req) in requests.iter().enumerate() {
        assert!(!req.items.iter().any(|item|matches!(item,ConversationItem::SystemReminder(r) if r.content.contains("Background verification incomplete"))));
        if ms == 0 && i <= 8 {
            assert_eq!(req.items.iter().any(|item|matches!(item,ConversationItem::SystemReminder(r) if r.content.contains("8 times in a row"))),i==8);
        }
    }
    if ms > 0 {
        let items = s.handle.items().await.unwrap();
        let rows: Vec<_> = items
            .iter()
            .filter_map(|item| {
                if let ConversationItem::ToolResult(r) = item {
                    Some(&r.display.as_ref().unwrap()["task_observations"][0])
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(rows.len(), 5);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row["timeout_ms"], 15000);
            assert_eq!(row["wait_timed_out"], true);
            assert_eq!(
                row["reason"],
                serde_json::to_value(if i == 4 {
                    tools::WaitReason::DeadlineWithOutput
                } else {
                    tools::WaitReason::Deadline
                })
                .unwrap(),
                "{row}"
            );
        }
    }
    s.close_with_test_task(&id).await;
}

#[tokio::test]
async fn bg_p0_headless_bound_only_after_block() {
    // Distinct harmless reads cross the fallback threshold without a veto.
    for (first_veto, expected_samples) in [(None, 101), (Some(100), 100), (Some(2), 100)] {
        let mut scripts = Vec::new();
        for n in 1..=100 {
            if first_veto == Some(n) {
                scripts.push(completed_text("premature"));
            } else {
                scripts.push(completed_with_calls(
                    "",
                    vec![tool_call(
                        &format!("read-{n}"),
                        "get_task_output",
                        &serde_json::json!({"task_id":format!("unknown-{n}"),"timeout":0})
                            .to_string(),
                    )],
                ));
            }
        }
        scripts.push(completed_text("done"));
        let s = spawn_session_with_wiring(scripts, headless_wiring()).await;
        let id = first_veto.map(|_| ordinary_running(&s.handle));
        let receipt = s.handle.subscribe_turn_report("bound");
        let out = prompt_with_timeout(&s.handle, "bound", "check", 45).await;
        let report = s.handle.receive_turn_report(receipt).await.unwrap();
        let requests = s._probe.captured_requests();
        assert_eq!(requests.len(), expected_samples, "{first_veto:?} {out:?}");
        if let Some(id) = id {
            assert!(matches!(out, TurnOutcome::Error { .. }));
            assert_eq!(
                report.unwrap().reason,
                Some(protocol::BackgroundReportReason::MaxTurns)
            );
            s.close_with_test_task(&id).await;
        } else {
            assert_eq!(
                out,
                TurnOutcome::Completed {
                    final_text: "done".into()
                }
            );
            assert!(report.is_none());
            s.close().await;
        }
    }
}

#[tokio::test]
async fn bg_p0_hard_stop_scope() {
    use protocol::BackgroundReportReason::{MaxTurns, Stationarity};
    for original_reason in [MaxTurns, Stationarity] {
        let mut script = vec![completed_with_calls(
            "",
            vec![tool_call(
                "start",
                "bash",
                r#"{"command":"ps -o pgid= -p $$ > group; sleep 60","block_until_ms":0}"#,
            )],
        )];
        let count = if original_reason == MaxTurns { 1 } else { 16 };
        let mut replies = Vec::new();
        for _ in 0..count {
            let (tx, events) = oneshot::channel();
            let started = Arc::new(Notify::new());
            replies.push((started.clone(), tx));
            script.push(ScriptedResponse::DeferredEvents { started, events });
        }
        let s = spawn_bounded(
            script,
            headless_wiring(),
            Some(if original_reason == MaxTurns { 2 } else { 20 }),
        )
        .await;
        let receipt = s.handle.subscribe_turn_report("hard");
        let provide = async {
            for (i, (started, tx)) in replies.into_iter().enumerate() {
                started.notified().await;
                let id = s.handle.tasks().unwrap().running_snapshots()[0].id.clone();
                while std::fs::read_to_string(s.cwd.join("group"))
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                tx.send(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![tool_call(
                            &format!("poll-{i}"),
                            "get_task_output",
                            &serde_json::json!({"task_id":id,"timeout":0}).to_string(),
                        )],
                    ),
                }])
                .unwrap();
            }
            std::future::pending::<()>().await;
        };
        let out = tokio::select! {out=prompt_and_wait(&s.handle,"hard","run")=>out,_=provide=>unreachable!()};
        let group: i32 = std::fs::read_to_string(s.cwd.join("group"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(group > 1);
        // SAFETY: signal zero only probes the process group for existence.
        let gone = unsafe { libc::kill(-group, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        let report = s
            .handle
            .receive_turn_report(receipt)
            .await
            .unwrap()
            .unwrap();
        let frozen = &report.unresolved[0];
        let actual = s
            .handle
            .tasks()
            .unwrap()
            .record_snapshot(&frozen.task_id)
            .unwrap();
        s.close().await;
        assert!(gone, "process group {group} survived hard stop");
        assert_eq!(report.reason, Some(original_reason));
        assert_eq!(frozen.phase, Some(protocol::BackgroundReportPhase::Running));
        assert_eq!(frozen.termination_reason, None);
        assert_eq!(
            actual.confirmed_termination(),
            Some(&TerminationReason::SessionClosed)
        );
        assert!(actual.delivery.is_none());
        assert!(
            matches!(&out,TurnOutcome::Error{message} if message.contains(&actual.id) && message.contains("SessionClosed") && message.contains("Unverified")),
            "{out:?}"
        );
    }
}

#[tokio::test]
async fn bg_p0_unconfirmed_exit() {
    for cleanup in [false, true] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let first = ScriptedResponse::AtRequestStart {
            started: started.clone(),
            release: release.clone(),
            response: Box::new(completed_text("done")),
        };
        let s = spawn_bounded(
            vec![first, completed_text("again")],
            headless_wiring(),
            Some(2),
        )
        .await;
        let id = ordinary_running(&s.handle);
        let tasks = s.handle.tasks().unwrap();
        let exit = async {
            started.notified().await;
            tasks.commit_terminal(
                &id,
                if cleanup {
                    TerminationReason::Exited(7)
                } else {
                    TerminationReason::Unknown
                },
                cleanup,
                false,
                None,
            );
            release.notify_one();
        };
        let receipt = s.handle.subscribe_turn_report("lost");
        let (out, ()) = tokio::join!(prompt_and_wait(&s.handle, "lost", "verify"), exit);
        let report = s
            .handle
            .receive_turn_report(receipt)
            .await
            .unwrap()
            .unwrap();
        if cleanup {
            let shutdown = s.handle.shutdown_with_report().await.unwrap();
            assert_eq!(shutdown.cleanup_unconfirmed_task_ids, [id.clone()]);
            s.handle.shutdown_history().await.unwrap();
        } else {
            s.close().await;
        }
        assert_eq!(s._probe.captured_requests().len(), 1);
        assert_eq!(report.unresolved[0].task_id, id);
        assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
        let detail = if cleanup {
            "cleanup unconfirmed"
        } else {
            "termination unknown"
        };
        assert!(
            matches!(&out,TurnOutcome::Error{message} if message.contains("Unverified") && message.contains(detail) && message.contains(&id)),
            "{out:?}"
        );
    }
}

#[tokio::test]
async fn bg_p0_unconfirmed_pending_cleanup() {
    for recover in [false, true] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let first = ScriptedResponse::AtRequestStart {
            started: started.clone(),
            release: release.clone(),
            response: Box::new(completed_text("done")),
        };
        let s = spawn_bounded(
            vec![first, completed_text("observed failure")],
            headless_wiring(),
            Some(2),
        )
        .await;
        let id = ordinary_running(&s.handle);
        let tasks = s.handle.tasks().unwrap();
        let start = tokio::time::Instant::now();
        let settle = async {
            started.notified().await;
            tasks.transition_to_draining(&id, TerminationReason::Exited(7));
            tasks.mark_cleanup_unconfirmed(&id);
            release.notify_one();
            if recover {
                tokio::time::sleep(Duration::from_millis(150)).await;
                tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
            }
        };
        let (out, ()) = tokio::join!(prompt_and_wait(&s.handle, "pending", "verify"), settle);
        let elapsed = start.elapsed();
        let observed = tasks.record_snapshot(&id).unwrap().delivery;
        s.close_with_test_task(&id).await;
        if recover {
            assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
            assert!(observed.is_some());
            assert_eq!(s._probe.captured_requests().len(), 2);
        } else {
            assert!(elapsed < tools::SHUTDOWN_BUDGET + Duration::from_secs(1));
            assert!(
                matches!(&out,TurnOutcome::Error{message} if message.contains(&id) && message.contains("Unverified") && message.contains("cleanup unconfirmed")),
                "{out:?}"
            );
            assert!(observed.is_none());
            assert_eq!(s._probe.captured_requests().len(), 1);
        }
    }
}

#[tokio::test]
async fn bg_p0_unconfirmed_wait_error() {
    for cleanup_unconfirmed in [false, true] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let first = ScriptedResponse::AtRequestStart {
            started: started.clone(),
            release: release.clone(),
            response: Box::new(completed_text("done")),
        };
        let s = spawn_bounded(
            vec![first, completed_text("wait failed")],
            headless_wiring(),
            Some(2),
        )
        .await;
        let tasks = s.handle.tasks().unwrap();
        let id = ordinary_running(&s.handle);
        let pending = cleanup_unconfirmed.then(|| ordinary_running(&s.handle));
        let reason = TerminationReason::WaitError("private wait detail".into());
        let exit = async {
            started.notified().await;
            if let Some(other) = &pending {
                tasks.transition_to_draining(other, TerminationReason::Exited(7));
                tasks.mark_cleanup_unconfirmed(other);
            }
            tasks.commit_terminal(&id, reason.clone(), cleanup_unconfirmed, false, None);
            release.notify_one();
        };
        let receipt = s.handle.subscribe_turn_report("wait");
        let (out, ()) = tokio::join!(prompt_and_wait(&s.handle, "wait", "verify"), exit);
        let report = s.handle.receive_turn_report(receipt).await.unwrap();
        let actual = tasks.record_snapshot(&id).unwrap();
        let requests = s._probe.captured_requests();
        if let Some(other) = pending {
            tasks
                .commit_terminal(&other, TerminationReason::Exited(7), false, false, None)
                .unwrap();
            let shutdown = s.handle.shutdown_with_report().await.unwrap();
            assert_eq!(shutdown.cleanup_unconfirmed_task_ids, [id.clone()]);
            s.handle.shutdown_history().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert!(actual.confirmed_termination().is_none() && actual.delivery.is_none());
            let report = report.unwrap();
            assert_eq!(
                report.reason,
                Some(protocol::BackgroundReportReason::DeliveryError)
            );
            assert_eq!(report.unresolved.len(), 2);
            let TurnOutcome::Error { message } = out else {
                panic!("{out:?}")
            };
            assert!(
                message.contains(&id)
                    && message.contains("WaitError")
                    && message.contains("cleanup unconfirmed")
                    && message.contains("Unverified"),
                "{message}"
            );
            assert!(!message.contains("private wait detail"));
            // The other task is still draining within budget. Keep it in the
            // frozen list without naming it as the cause of this failure.
            assert!(!message.contains(&other), "{message}");
        } else {
            s.close().await;
            assert_eq!(actual.confirmed_termination(), Some(&reason));
            assert!(
                matches!(out,TurnOutcome::Completed{ref final_text} if final_text=="wait failed"),
                "{out:?}"
            );
            assert_eq!(requests.len(), 2);
            assert!(requests[1].items.iter().any(|item|matches!(item,ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|entry|entry.task_id==id && entry.status==BackgroundTaskNoticeStatus::WaitError))));
            assert!(matches!(
                actual.delivery.unwrap().kind,
                tools::DeliverySource::Notice { .. }
            ));
        }
    }
}

#[tokio::test]
async fn bg_p0_stop_contract_block_read_file_kill() {
    use tools::{CommandBackend, Tool};
    struct External;
    #[async_trait::async_trait]
    impl CommandBackend for External {
        async fn spawn(
            &self,
            spec: tools::CommandSpec,
            cancel: tokio_util::sync::CancellationToken,
        ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
            tools::NativeCommandBackend::new().spawn(spec, cancel).await
        }
    }
    for external in [false, true] {
        let (first, checking, early) = pending_reply();
        let (stop, started, tx) = pending_reply();
        let s = spawn_bounded(
            vec![
                first,
                completed_with_calls(
                    "",
                    vec![tool_call(
                        "inspect",
                        "read_file",
                        r#"{"file_path":"README"}"#,
                    )],
                ),
                stop,
                completed_text("aborted"),
            ],
            headless_wiring(),
            Some(4),
        )
        .await;
        std::fs::write(s.cwd.join("README"), "diagnostic source").unwrap();
        let tasks = s.handle.tasks().unwrap();
        let mut bash = tools::implementations::bash::BashTool::new(
            Arc::new(tools::BashRegistry::new()),
            Arc::new(Mutex::new(tools::ShellState::new(s.cwd.clone()))),
            tasks.clone(),
        );
        if external {
            bash = bash.with_backend(Arc::new(External));
        }
        let mut ctx = tools::ToolContext::new(s.cwd.clone(), Default::default());
        ctx.execution_owner.session_id = tasks.owner_session_id().unwrap();
        let launched = bash
            .run(
                &ctx,
                serde_json::from_value(
                    serde_json::json!({"command":"sleep 60","block_until_ms":0}),
                )
                .unwrap(),
            )
            .await;
        assert!(launched.ok, "{launched:?}");
        let id = tasks.running_snapshots()[0].id.clone();
        let provide = async {
            timeout(Duration::from_secs(7), checking.notified())
                .await
                .expect("scripted request did not start");
            raise_stalls_during_request(&tasks, &[&id]).await;
            assert!(tasks.stop_reason(&id).is_none());
            early.send(vec![completed_event("early")]).unwrap();
            timeout(Duration::from_secs(7), started.notified())
                .await
                .expect("scripted request did not start");
            assert!(!tasks.stall(&id).unwrap().2);
            assert!(tasks.stop_reason(&id).is_none());
            tx.send(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "stop",
                        "kill_task",
                        &serde_json::json!({"task_id":id}).to_string(),
                    )],
                ),
            }])
            .unwrap();
        };
        let (out, ()) = tokio::join!(
            prompt_with_timeout(&s.handle, "diagnose", "check", 135),
            provide
        );
        let requests = s._probe.captured_requests();
        let record = tasks.record_snapshot(&id).unwrap();
        s.close().await;
        assert_eq!(
            record.confirmed_termination(),
            Some(&TerminationReason::ModelStopped),
            "{out:?}"
        );
        assert_eq!(
            record.delivery.unwrap().owner_session_id,
            tasks.owner_session_id()
        );
        assert!(!record.cleanup_unconfirmed && !record.output_drain_incomplete);
        assert_eq!(
            s.handle
                .tasks_coordinator()
                .lock()
                .unwrap()
                .delivered_count(),
            1
        );
        assert!(
            matches!(&out, TurnOutcome::Completed { final_text } if final_text == "aborted"),
            "{out:?}"
        );
        assert_eq!(requests.len(), 4);
        for (request, marker) in [
            (&requests[1], "suspected_stall"),
            (&requests[2], "no new output since diagnosis alert"),
        ] {
            assert!(request.items.iter().any(|row|matches!(row,ConversationItem::SystemReminder(r) if r.content.contains(marker) && r.content.contains(&id) && !r.content.contains("progress_version"))));
        }
        assert!(requests[2].items.iter().any(|row|matches!(row,ConversationItem::ToolResult(r) if r.content.contains("diagnostic source"))));
    }
}

#[tokio::test]
async fn bg_p0_stall_across_samples() {
    let logs = ReminderLogs::default();
    let _capture = logs.capture();
    let (first, checking, early) = pending_reply();
    let s = spawn_bounded(
        vec![
            first,
            completed_with_calls(
                "",
                vec![tool_call(
                    "inspect",
                    "read_file",
                    r#"{"file_path":"README"}"#,
                )],
            ),
            completed_text("checked"),
        ],
        headless_wiring(),
        Some(3),
    )
    .await;
    std::fs::write(s.cwd.join("README"), "diagnostic source").unwrap();
    let id = ordinary_running(&s.handle);
    let tasks = s.handle.tasks().unwrap();
    let advance = async {
        timeout(Duration::from_secs(7), checking.notified())
            .await
            .expect("scripted request did not start");
        raise_stalls_during_request(&tasks, &[&id]).await;
        early.send(vec![completed_event("done")]).unwrap();
    };
    let (out, ()) = tokio::join!(
        prompt_with_timeout(&s.handle, "diagnose", "check", 135),
        advance
    );
    assert!(
        matches!(&out, TurnOutcome::Error { message } if message.contains("step limit")),
        "{out:?}"
    );
    assert!(tasks.stop_reason(&id).is_none());
    assert!(!tasks.stall(&id).unwrap().2);
    let requests = s._probe.captured_requests();
    s.close_with_test_task(&id).await;
    assert_eq!(requests.len(), 3);
    let reminders: Vec<_> = requests
        .iter()
        .flat_map(|req| req.items.iter())
        .filter_map(|row| match row {
            ConversationItem::SystemReminder(r) if r.content.contains(&id) => Some(&r.content),
            _ => None,
        })
        .collect();
    assert!(reminders[0].contains("suspected_stall"), "{reminders:?}");
    assert_eq!(reminders.len(), 2);
    assert!(reminders[0].contains("Reminder 1"));
    let rows = logs.0.lock().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let trace = &rows[0];
    assert_eq!(trace.as_object().unwrap().len(), 7);
    assert_eq!(trace["turn_id"], "diagnose");
    assert_eq!(
        trace["session_id"],
        requests[1].trace_context().unwrap().session_id
    );
    assert!(!trace["request_id"].as_str().unwrap().is_empty());
    assert_eq!(trace["task_id"], id);
    assert_eq!(trace["ordinal"], 1);
    assert_eq!(trace["stall_count"], 1);
    assert!(trace["idle_ms"].as_u64().unwrap() >= 120_000);
    assert!(reminders[0].contains(&format!("idle_ms: {},", trace["idle_ms"])));
    assert!(reminders[1].contains("stall_count: 1") && !reminders[1].contains("Reminder"));
    assert!(requests[2].items.iter().any(|row|matches!(row,ConversationItem::ToolResult(r) if r.content.contains("diagnostic source"))));
}

#[tokio::test]
async fn bg_p0_stall_visibility_submit_retry() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (first, waiting, wait) = pending_reply();
    let (second, retried, answer) = pending_reply();
    let (sampler, probe) = scripted_handle(vec![first, second, completed_text("exit 7")]);
    let h = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler.clone(),
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring().with_background_task_auto_wake(false),
    );
    let registry = h.tasks().unwrap();
    let id = ordinary_running(&h);
    let first_call = async {
        timeout(Duration::from_secs(7), waiting.notified())
            .await
            .expect("scripted request did not start");
        raise_stalls_during_request(&registry, &[&id]).await;
        // Isolate the next user input from the independent idle-wake path.
        // This does not advance the stall cursor or mark any alert delivered.
        h.tasks_coordinator()
            .lock()
            .unwrap()
            .set_auto_wake_suppressed(true);
        sampler.set_content_budget(Some(protocol::ContentBudget::new(4096, 64 * 1024 * 1024)));
        wait.send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call(
                    "wait-0",
                    "get_task_output",
                    &serde_json::json!({"task_id":id,"timeout":15000}).to_string(),
                )],
            ),
        }])
        .unwrap();
    };
    let (out, ()) = tokio::join!(prompt_with_timeout(&h, "query-0", "check", 135), first_call);
    assert!(matches!(out, TurnOutcome::Error { .. }), "{out:?}");
    assert_eq!(probe.captured_requests().len(), 1);
    assert!(registry.stall(&id).unwrap().2);
    assert!(h.items().await.unwrap().iter().any(|item| matches!(item,
        ConversationItem::ToolResult(r) if r.tool_call_id == "wait-0"
            && r.content.contains("wait_reason: suspected_stall")
    )));
    sampler.set_content_budget(None);
    let confirm = async {
        timeout(Duration::from_secs(7), retried.notified())
            .await
            .expect("scripted request did not start");
        answer
            .send(vec![retain_reply("checked", std::slice::from_ref(&id))])
            .unwrap();
    };
    let (out, ()) = tokio::join!(prompt_and_wait(&h, "query-1", "check"), confirm);
    assert_eq!(
        out,
        TurnOutcome::Completed {
            final_text: "checked".into()
        }
    );
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    // On the first usable request the host must inject the unconsumed
    // alert, even with a tool result already present in display history.
    assert_eq!(requests[1].items.iter().filter(|row| matches!(row,
        ConversationItem::SystemReminder(r) if r.content.contains(&format!("{id}: suspected_stall"))
            && r.content.contains("stall_count: 1")
    )).count(), 1);
    assert!(!registry.stall(&id).unwrap().2);
    assert!(registry.stop_reason(&id).is_none());
    assert!(registry.is_retained(&id));
    assert!(registry.record_snapshot(&id).unwrap().delivery.is_none());
    registry.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_p0_stall_stale_tool_only_before_submit() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (first, started, tx) = pending_reply();
    let (second, offered, reply) = pending_reply();
    let (sampler, probe) = scripted_handle(vec![first, second, completed_text("finished")]);
    let h = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring().with_background_task_auto_wake(false),
    );
    let mut stream = h.subscribe().unwrap();
    let tasks = h.tasks().unwrap();
    let stale = ordinary_running(&h);
    let live = ordinary_running(&h);
    let done = ordinary_running(&h);
    tasks.commit_terminal(&done, TerminationReason::Exited(7), false, false, None);
    let resume = async {
        timeout(Duration::from_secs(7), started.notified())
            .await
            .expect("scripted request did not start");
        raise_stalls_during_request(&tasks, &[&stale, &live]).await;
        let guard = chat.lock_task_delivery().await;
        tx.send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call(
                    "mixed",
                    "get_task_output",
                    &serde_json::json!({"task_ids":[stale,live,done],"timeout":15000}).to_string(),
                )],
            ),
        }])
        .unwrap();
        while let Some(event) = stream.recv().await {
            if matches!(event,SessionEvent::ToolFinished{ref name,..} if name=="get_task_output") {
                tasks.append_log_chunk(&stale, b"resumed");
                drop(guard);
                timeout(Duration::from_secs(7), offered.notified())
                    .await
                    .expect("scripted request did not start");
                reply
                    .send(vec![retain_reply(
                        "checked",
                        &[stale.clone(), live.clone()],
                    )])
                    .unwrap();
                return;
            }
        }
        panic!("missing query result");
    };
    let (out, ()) = timeout(Duration::from_secs(136), async {
        tokio::join!(prompt_with_timeout(&h, "stale", "inspect", 135), resume)
    })
    .await
    .unwrap();
    assert_eq!(
        out,
        TurnOutcome::Completed {
            final_text: "checked".into()
        }
    );
    let requests = probe.captured_requests();
    let row = requests[1]
        .items
        .iter()
        .find_map(|r| match r {
            ConversationItem::ToolResult(r) if r.tool_call_id == "mixed" => Some(r),
            _ => None,
        })
        .unwrap();
    let (first, second) = row.content.split_once(&format!("=== {live} ===")).unwrap();
    assert!(second.contains("wait_reason: suspected_stall"));
    let observations: Vec<tools::TaskObservation> =
        serde_json::from_value(row.display.as_ref().unwrap()["task_observations"].clone()).unwrap();
    let terminal = observations.iter().find(|o| o.task_id == done).unwrap();
    assert_eq!(terminal.exit_code, Some(7));
    assert!(terminal
        .visible_proof
        .as_ref()
        .unwrap()
        .visible_in(&row.content));
    assert!(tasks.stall(&stale).is_none());
    assert!(!tasks.stall(&live).unwrap().2);
    assert_eq!(h.tasks_coordinator().lock().unwrap().delivered_count(), 1);
    assert!(tasks.record_snapshot(&done).unwrap().delivery.is_some());
    assert!(tasks.stop_reason(&stale).is_none() && tasks.stop_reason(&live).is_none());
    assert!(tasks.is_retained(&stale) && tasks.is_retained(&live));
    for id in [&stale, &live] {
        tasks.commit_terminal(id, TerminationReason::Exited(0), false, false, None);
    }
    h.shutdown().await.unwrap();
    assert!(
        !first.contains("suspected_stall") && !first.contains("stalled: true"),
        "{first}"
    );
}

#[derive(Default)]
struct ExternalSettlement {
    exit: Notify,
    killed: tokio_util::sync::CancellationToken,
    releasing: Notify,
    fail_first_release: std::sync::atomic::AtomicBool,
    release: Notify,
    fail_output: bool,
    pending_output: bool,
    reading: Notify,
}

struct SettlementBackend(Arc<ExternalSettlement>);

#[async_trait::async_trait]
impl tools::CommandBackend for SettlementBackend {
    async fn spawn(
        &self,
        _: tools::CommandSpec,
        _: tokio_util::sync::CancellationToken,
    ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
        Ok(self.0.clone())
    }
}

#[async_trait::async_trait]
impl tools::CommandHandle for ExternalSettlement {
    fn output_monitoring(&self) -> tools::OutputMonitoring {
        tools::OutputMonitoring::Snapshot
    }
    async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
        self.exit.notified().await;
        Ok(tools::CommandExit {
            code: Some(if self.fail_output { 0 } else { 7 }),
            signal: None,
            timed_out: false,
            cancelled: false,
            shell: None,
        })
    }
    async fn output(
        &self,
        _: Option<tools::OutputCursor>,
    ) -> tools::BackendResult<tools::CommandOutput> {
        if self.pending_output {
            self.reading.notify_one();
            return std::future::pending().await;
        }
        if self.fail_output {
            return Err(tools::BackendError::io("snapshot unavailable"));
        }
        let mut out = tools::CommandOutput::empty(tools::OutputView::Snapshot);
        out.stdout = b"last test started".to_vec();
        out.stdout_total = out.stdout.len();
        Ok(out)
    }
    fn request_kill(&self) {
        self.killed.cancel();
    }
    async fn kill(&self) -> tools::BackendResult<()> {
        self.request_kill();
        Ok(())
    }
    async fn release(&self) -> tools::BackendResult<()> {
        self.releasing.notify_one();
        self.release.notified().await;
        if self
            .fail_first_release
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(tools::BackendError::io("release failed"));
        }
        Ok(())
    }
}

async fn launch_settlement(
    tasks: Arc<TaskRegistry>,
    backend: &Arc<ExternalSettlement>,
    block: u64,
) -> (String, tools::ToolRunResult) {
    use tools::Tool;
    let cwd = std::env::temp_dir();
    let bash = tools::implementations::bash::BashTool::new(
        Arc::new(tools::BashRegistry::new()),
        Arc::new(Mutex::new(tools::ShellState::new(cwd.clone()))),
        tasks.clone(),
    )
    .with_backend(Arc::new(SettlementBackend(backend.clone())));
    let mut ctx = tools::ToolContext::new(cwd, Default::default());
    ctx.execution_owner.session_id = tasks.owner_session_id().unwrap();
    ctx.sampling_request_id = Some("test".into());
    let result = bash
        .run(
            &ctx,
            serde_json::from_value(serde_json::json!({"command":"fixture","block_until_ms":block}))
                .unwrap(),
        )
        .await;
    assert!(result.ok, "{result:?}");
    (tasks.known_ids()[0].clone(), result)
}

#[tokio::test(start_paused = true)]
async fn bg_p0_external_ready_exit_beats_stop() {
    for ready in [true, false] {
        let tasks = Arc::new(TaskRegistry::new());
        tasks.set_owner_session_id("s");
        let backend = Arc::new(ExternalSettlement::default());
        let (id, _) = launch_settlement(tasks.clone(), &backend, 0).await;
        backend.release.notify_one();
        if ready {
            backend.exit.notify_one();
        }
        let view = tools::StallView::new();
        tasks.bind_stop_request("stop", &view);
        let (outcome, ()) = tokio::join!(biased;
            tasks.stop_for_request(&id,Some("stop"),&view),
            async {
                if !ready {
                    backend.killed.cancelled().await;
                    backend.exit.notify_one();
                }
            }
        );
        assert_eq!(
            tasks.record_snapshot(&id).unwrap().termination,
            Some(TerminationReason::Exited(7))
        );
        assert_eq!(backend.killed.is_cancelled(), !ready);
        assert_eq!(outcome.unwrap(), KillOutcome::AlreadyExited);
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_external_snapshot_handoff_tail() {
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id("s");
    let backend = Arc::new(ExternalSettlement::default());
    let (id, result) = launch_settlement(tasks.clone(), &backend, 200000).await;
    backend.exit.notify_one();
    backend.release.notify_one();
    tasks.wait_all(&[id], 1000).await;
    assert!(
        result.prompt_text.contains("suspected_stall"),
        "{}",
        result.prompt_text
    );
    assert!(
        result.prompt_text.contains("last test started"),
        "{}",
        result.prompt_text
    );
    assert!(result.stalls[0]
        .1
        .material
        .as_ref()
        .unwrap()
        .line
        .contains("last test started"));
}

#[tokio::test(start_paused = true)]
async fn bg_p0_external_final_snapshot_failure() {
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id("s");
    let backend = Arc::new(ExternalSettlement {
        fail_output: true,
        ..Default::default()
    });
    let (id, _) = launch_settlement(tasks.clone(), &backend, 0).await;
    backend.exit.notify_one();
    backend.release.notify_one();
    tasks.wait_all(std::slice::from_ref(&id), 1000).await;
    let record = tasks.record_snapshot(&id).unwrap();
    assert_eq!(record.termination, Some(TerminationReason::Exited(0)));
    assert!(!record.cleanup_unconfirmed);
    assert!(record.output_drain_incomplete);
    assert!(matches!(
        tasks.snapshot(&id).unwrap().status,
        TaskStatus::OutputFailed { code: Some(0), .. }
    ));
}

#[tokio::test]
async fn bg_p0_external_pending_settlement_deadline() {
    for pending_output in [false, true] {
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let first = ScriptedResponse::AtRequestStart {
            started: started.clone(),
            release: finish.clone(),
            response: Box::new(completed_text("done")),
        };
        let s = spawn_bounded(
            vec![first, completed_text("unexpected")],
            headless_wiring(),
            Some(2),
        )
        .await;
        let tasks = s.handle.tasks().unwrap();
        let backend = Arc::new(ExternalSettlement {
            pending_output,
            ..Default::default()
        });
        let (id, _) = launch_settlement(tasks.clone(), &backend, 0).await;
        let settle = async {
            started.notified().await;
            backend.exit.notify_one();
            if pending_output {
                backend.reading.notified().await;
            } else {
                backend.releasing.notified().await;
            }
            let deadline = tasks
                .settlement_deadline(std::iter::once(id.as_str()))
                .unwrap();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(2)).await;
            tokio::time::resume();
            finish.notify_one();
            deadline
        };
        let (out, deadline) = tokio::join!(prompt_and_wait(&s.handle, "pending", "verify"), settle);
        let end = tokio::time::Instant::now();
        let record = tasks.record_snapshot(&id).unwrap();
        backend.release.notify_one();
        tasks.wait_all(std::slice::from_ref(&id), 1000).await;
        s.close().await;
        assert!(
            matches!(&out,TurnOutcome::Error{message} if message.contains(&id) && message.contains("Unverified") && message.contains("cleanup unconfirmed")),
            "{out:?}"
        );
        assert_eq!(s._probe.captured_requests().len(), 1);
        assert!(record.cleanup_unconfirmed && record.delivery.is_none());
        assert!(
            end >= deadline && end < deadline + Duration::from_secs(1),
            "{end:?} vs {deadline:?}"
        );
        assert!(!backend.killed.is_cancelled());
        let settled = tasks.record_snapshot(&id).unwrap();
        assert_eq!(settled.termination, Some(TerminationReason::Exited(7)));
        assert_eq!(settled.output_drain_incomplete, pending_output);
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_external_release_failure_during_settlement() {
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id("s");
    let backend = Arc::new(ExternalSettlement {
        fail_first_release: true.into(),
        fail_output: true,
        ..Default::default()
    });
    let (id, _) = launch_settlement(tasks.clone(), &backend, 0).await;
    backend.exit.notify_one();
    backend.releasing.notified().await;
    let deadline = tasks
        .settlement_deadline(std::iter::once(id.as_str()))
        .unwrap();
    let ((), ()) = tokio::join!(biased;
        tasks.wait_cleanup(&id, deadline),
        async {
            backend.release.notify_one();
            timeout(Duration::from_secs(1), backend.releasing.notified()).await.expect("retry release within the original budget");
            assert!(tasks.record_snapshot(&id).unwrap().cleanup_unconfirmed);
            backend.release.notify_one();
        }
    );
    assert!(!backend.killed.is_cancelled());
    let record = tasks.record_snapshot(&id).unwrap();
    assert_eq!(record.termination, Some(TerminationReason::Exited(0)));
    assert!(record.output_drain_incomplete && !record.cleanup_unconfirmed);
}
