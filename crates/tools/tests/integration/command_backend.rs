use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::bash::fresh_stop;
use tools::implementations::bash::{BashArgs, BashTool};
use tools::implementations::kill_task::{KillTaskArgs, KillTaskTool};
use tools::implementations::task_output::{TaskOutputArgs, TaskOutputTool};
use tools::{
    command_model_text, BackgroundTask, BashRegistry, ClientCommandBackend, CommandBackend,
    CommandHandle, CommandOutput, CommandSpec, ExecutionOwner, HelperCommandBackend, KillOutcome,
    NativeCommandBackend, OutputCursor, OutputView, OwnedStateDump, SandboxRequirement, ShellState,
    ShellStateSnapshot, TaskRegistry, TaskStatus, Tool, ToolContext,
};

fn owner() -> ExecutionOwner {
    ExecutionOwner {
        session_id: "session-1".into(),
        executor_id: Some("executor-1".into()),
        turn_id: Some("turn-1".into()),
    }
}

fn required_spec(dir: &std::path::Path, command: &str) -> CommandSpec {
    let mut spec = CommandSpec::new(
        command.to_string(),
        dir.to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        owner(),
        SandboxRequirement::Required,
    );
    spec.acp_confirmed = true;
    spec.client_terminal = true;
    spec
}

fn shell_snapshot(state: &Mutex<ShellState>) -> ShellStateSnapshot {
    state.lock().expect("shell state").snapshot()
}

fn bash_tool(
    state: Arc<Mutex<ShellState>>,
    tasks: Arc<TaskRegistry>,
    backend: Arc<dyn CommandBackend>,
) -> BashTool {
    BashTool::new(Arc::new(BashRegistry::new()), state, tasks).with_backend(backend)
}

fn ctx(dir: &std::path::Path) -> ToolContext {
    ToolContext::new(dir.to_path_buf(), CancellationToken::new()).with_execution(owner())
}

#[cfg(unix)]
#[test]
fn shell_state_cleanup_failure_remains_retryable() {
    struct RemoveBlocker(std::path::PathBuf);
    impl Drop for RemoveBlocker {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    let mut dump = OwnedStateDump::create(owner()).unwrap();
    let path = dump.path().to_path_buf();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let _blocker = RemoveBlocker(path.clone());

    assert!(
        dump.cleanup(&owner()).is_err(),
        "the real directory cannot be removed as a file"
    );
    assert!(
        dump.cleanup(&owner()).is_err(),
        "the same unresolved deletion must not report success on retry"
    );
    assert!(
        path.is_dir(),
        "failed cleanup must leave the blocking entry untouched"
    );
    std::fs::remove_dir(&path).unwrap();
    assert!(
        dump.cleanup(&owner()).is_ok(),
        "cleanup may complete after the path is absent"
    );
    assert!(
        dump.cleanup(&owner()).is_ok(),
        "confirmed cleanup remains idempotent"
    );
}

#[tokio::test]
async fn native_foreground_and_background_state() {
    let dir = tempfile::tempdir().unwrap();
    let expected_cwd = dir.path().join("nested");
    std::fs::create_dir(&expected_cwd).unwrap();
    let marker = dir.path().join("sandbox-must-not-run");

    let native = Arc::new(NativeCommandBackend::new());
    let helper = Arc::new(HelperCommandBackend::with_client_claims(true, true));
    let client = Arc::new(ClientCommandBackend::with_client_claims(true, true));
    let spec = required_spec(dir.path(), &format!("touch '{}'", marker.display()));
    for backend in [
        native.clone() as Arc<dyn CommandBackend>,
        helper.clone() as Arc<dyn CommandBackend>,
        client.clone() as Arc<dyn CommandBackend>,
    ] {
        let error = match backend.spawn(spec.clone(), CancellationToken::new()).await {
            Err(error) => error,
            Ok(_) => panic!("required sandbox must not spawn"),
        };
        assert_eq!(error.kind(), tools::BackendErrorKind::Denied);
    }
    assert_eq!(native.creates(), 0);
    assert_eq!(native.spawns(), 0);
    assert_eq!(helper.creates(), 0);
    assert_eq!(helper.spawns(), 0);
    assert_eq!(client.creates(), 0);
    assert_eq!(client.spawns(), 0);
    assert!(!marker.exists(), "sandbox denial must not create or spawn");

    let denied = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        Arc::new(TaskRegistry::new()),
        native.clone(),
    );
    let mut denied_ctx = ctx(dir.path());
    denied_ctx.sandbox = SandboxRequirement::Required;
    denied_ctx.acp_confirmed = true;
    let denied_run = denied
        .run(
            &denied_ctx,
            BashArgs {
                command: format!("touch '{}'", marker.display()),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(!denied_run.ok, "{}", denied_run.prompt_text);
    assert_eq!(native.creates(), 0);
    assert_eq!(native.spawns(), 0);
    assert!(!marker.exists());

    let state = Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf())));
    let registry = Arc::new(TaskRegistry::new());
    registry.set_owner_session_id(owner().session_id);
    let tool = bash_tool(
        state.clone(),
        registry.clone(),
        Arc::new(NativeCommandBackend::new()),
    );
    let foreground_run = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: format!(
                    "cd '{}' && export DEMO='super-secret'",
                    expected_cwd.display()
                ),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(foreground_run.ok, "{}", foreground_run.prompt_text);
    let foreground = shell_snapshot(&state);
    assert_eq!(foreground.cwd, expected_cwd);
    assert!(foreground.exports.contains("export DEMO="));
    assert!(
        foreground.exports.contains("super-secret"),
        "snapshot fields stay readable"
    );
    assert!(
        !format!("{foreground:?}").contains("super-secret"),
        "shell snapshot debug must not print exports"
    );

    let started = Instant::now();
    let timed = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "sleep 30".into(),
                timeout: Some(200),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!timed.ok, "{}", timed.prompt_text);
    assert!(timed.prompt_text.to_lowercase().contains("timeout"));
    assert_eq!(shell_snapshot(&state), foreground);

    let bytes = Arc::new(NativeCommandBackend::new());
    let mut byte_spec = CommandSpec::new(
        "printf '\\377\\376'".into(),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        owner(),
        SandboxRequirement::NotRequired,
    );
    byte_spec.capture_shell_state = false;
    let handle = bytes
        .spawn(byte_spec, CancellationToken::new())
        .await
        .expect("not-required command runs");
    let first_exit = handle.wait().await.expect("wait");
    let second_exit = handle.wait().await.expect("repeated wait");
    assert_eq!(first_exit.code, second_exit.code);
    let output = handle.output(None).await.expect("snapshot output");
    assert_eq!(output.view, OutputView::Snapshot);
    assert_eq!(output.stdout, vec![0xff, 0xfe]);
    assert!(!output.truncated);
    let text = command_model_text(&output);
    assert!(text.contains('\u{FFFD}'), "{text:?}");
    assert_ne!(text.as_bytes(), output.stdout.as_slice());
    let chunk = handle
        .output(Some(OutputCursor {
            stdout: 0,
            stderr: 0,
        }))
        .await
        .expect("chunk output");
    assert_eq!(chunk.view, OutputView::Chunk);
    assert_eq!(chunk.stdout, vec![0xff, 0xfe]);
    handle.release().await.expect("release");
    handle.release().await.expect("repeated release");

    let before_background = shell_snapshot(&state);
    let mut before_launch = ctx(dir.path());
    before_launch.sampling_request_id = Some("before-launch".into());
    registry.bind_stop_request("before-launch", &before_launch.stall_view);
    let immediate = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "cd / && export DEMO='background-must-not-stick'; sleep 30".into(),
                timeout: None,
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(immediate.ok, "{}", immediate.prompt_text);
    let immediate_id = task_id(&immediate.prompt_text);
    assert!(immediate_id.starts_with("b-"), "{immediate_id}");
    let background = ObservedBackground {
        parent_state: shell_snapshot(&state),
    };
    assert_eq!(background.parent_state, before_background);

    let running = registry.wait(&immediate_id, 0).await.expect("running");
    let running_again = registry
        .wait(&immediate_id, 0)
        .await
        .expect("repeated wait");
    assert_eq!(running.status, running_again.status);
    assert!(running.status.is_running());
    let output_tool = TaskOutputTool {
        tasks: registry.clone(),
    };
    let snap = output_tool
        .run(
            &ctx(dir.path()),
            TaskOutputArgs {
                task_ids: vec![immediate_id.clone()],
                timeout: Some(0),
            },
        )
        .await;
    assert!(snap.ok, "{}", snap.prompt_text);
    assert!(snap.prompt_text.contains("running"), "{}", snap.prompt_text);

    let kill_tool = KillTaskTool {
        tasks: registry.clone(),
    };
    registry
        .prepare_stop_call("before-launch", &immediate_id)
        .await;
    let stale = kill_tool
        .run(
            &before_launch,
            KillTaskArgs {
                task_id: immediate_id.clone(),
            },
        )
        .await;
    assert!(!stale.ok && stale.prompt_text.contains("Stop refused"));
    assert!(registry.stop_reason(&immediate_id).is_none());
    assert!(registry
        .snapshot(&immediate_id)
        .unwrap()
        .status
        .is_running());
    let stop = fresh_stop(ctx(dir.path()), &registry, &immediate_id).await;
    assert_ne!(stop.sampling_request_id, before_launch.sampling_request_id);
    let killed = kill_tool
        .run(
            &stop,
            KillTaskArgs {
                task_id: immediate_id.clone(),
            },
        )
        .await;
    assert!(killed.ok, "{}", killed.prompt_text);
    assert_eq!(
        registry.record_snapshot(&immediate_id).unwrap().termination,
        Some(tools::TerminationReason::ModelStopped)
    );
    assert!(
        killed.prompt_text.contains("killed"),
        "{}",
        killed.prompt_text
    );
    assert_eq!(
        registry.kill(&immediate_id).await,
        KillOutcome::AlreadyExited
    );
    let after_kill = output_tool
        .run(
            &ctx(dir.path()),
            TaskOutputArgs {
                task_ids: vec![immediate_id.clone()],
                timeout: Some(2_000),
            },
        )
        .await;
    assert!(
        after_kill.prompt_text.contains("killed") || after_kill.prompt_text.contains("signal"),
        "{}",
        after_kill.prompt_text
    );
    assert_eq!(shell_snapshot(&state), before_background);

    let moved = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "cd / && export DEMO='moved'; sleep 30".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: Some(150),
            },
        )
        .await;
    assert!(moved.ok, "{}", moved.prompt_text);
    let moved_id = task_id(&moved.prompt_text);
    assert!(moved_id.starts_with("b-"), "{moved_id}");
    assert_eq!(shell_snapshot(&state), before_background);

    for index in 0..70 {
        let finished = tool
            .run(
                &ctx(dir.path()),
                BashArgs {
                    command: format!("true # {index}"),
                    timeout: None,
                    description: None,
                    block_until_ms: Some(0),
                },
            )
            .await;
        assert!(finished.ok, "{}", finished.prompt_text);
        let running: Vec<_> = registry
            .running_snapshots()
            .into_iter()
            .map(|snap| snap.id)
            .collect();
        if running.len() >= 16 {
            registry.wait_all(&running, 5_000).await;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snaps = registry.snapshots();
        for snap in &snaps {
            if !snap.status.is_running() {
                registry.confirm_delivery(tools::TerminalDelivery {
                    owner_session_id: registry.owner_session_id(),
                    ..tools::TerminalDelivery::for_test(&snap.id)
                });
            }
        }
        let snaps = registry.snapshots();
        let true_running = snaps
            .iter()
            .filter(|snap| snap.command.starts_with("true #") && snap.status.is_running())
            .count();
        let finished = snaps
            .iter()
            .filter(|snap| !snap.status.is_running())
            .count();
        if true_running == 0 && finished == 64 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "completed tasks were not pruned to the limit: running {true_running} finished {finished}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(registry.completed_limit(), 64);
    registry.kill(&moved_id).await;
    registry.kill_all().await;

    let mut dump = OwnedStateDump::create(owner()).unwrap();
    let path = dump.path().to_path_buf();
    assert_eq!(dump.owner(), &owner());
    let other = ExecutionOwner {
        session_id: "other".into(),
        executor_id: None,
        turn_id: None,
    };
    assert!(dump.cleanup(&other).is_err());
    assert!(path.exists(), "mismatched owner must not delete the dump");
    assert!(dump.cleanup(&owner()).is_ok());
    assert!(!path.exists());
}

struct ObservedBackground {
    parent_state: ShellStateSnapshot,
}

fn task_id(text: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .unwrap()
        .trim()
        .to_string()
}

async fn wait_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn native_release_does_not_confirm_while_command_is_running() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let proceed = dir.path().join("proceed");
    let command = format!(
        "printf started > '{}'; while [ ! -f '{}' ]; do sleep 0.01; done; exit 0",
        started.display(),
        proceed.display(),
    );
    let mut spec = CommandSpec::new(
        command,
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.capture_shell_state = true;
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    wait_file(&started).await;
    let premature = handle.release().await;
    std::fs::write(&proceed, b"continue").unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(3), handle.wait())
        .await
        .unwrap()
        .unwrap();
    let confirmed = handle.release().await;
    assert_eq!(exit.code, Some(0));
    assert!(
        premature.is_err(),
        "release must not report success while the command still runs"
    );
    assert!(
        confirmed.is_ok(),
        "release may complete once the supervisor has finished"
    );
}

async fn wait_stdout_at_least(handle: &dyn CommandHandle, min: u64) -> CommandOutput {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = handle.output(None).await.expect("snapshot");
        if snap.cursor.stdout >= min {
            return snap;
        }
        assert!(
            Instant::now() < deadline,
            "stdout stayed at {} before {min}",
            snap.cursor.stdout
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn truncated_chunk_cursor_follows_tail_slide() {
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let more = dir.path().join("more");
    let done = dir.path().join("done");
    let script = dir.path().join("slide.sh");
    std::fs::write(
        &script,
        format!(
            "python3 -c 'import sys; sys.stdout.buffer.write(b\"A\"*40000); sys.stdout.flush()'\n\
             : > '{}'\n\
             while [ ! -f '{}' ]; do sleep 0.02; done\n\
             python3 -c 'import sys; sys.stdout.buffer.write(b\"B\"*100); sys.stdout.flush()'\n\
             : > '{}'\n",
            ready.display(),
            more.display(),
            done.display(),
        ),
    )
    .unwrap();
    let backend = NativeCommandBackend::new();
    let mut spec = CommandSpec::new(
        format!("sh '{}'", script.display()),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_secs(15),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.capture_shell_state = false;
    let handle = backend
        .spawn(spec, CancellationToken::new())
        .await
        .expect("spawn");
    wait_file(&ready).await;
    let snap = wait_stdout_at_least(handle.as_ref(), 40_000).await;
    assert!(snap.truncated, "first wave should exceed the output budget");
    assert!(
        command_model_text(&snap).contains("[truncated"),
        "snapshot model text should mark truncation"
    );
    assert_eq!(snap.cursor.stdout, 40_000);
    assert_eq!(snap.cursor.stdout, snap.stdout_total as u64);
    let head = snap.stdout_head_span.expect("stdout head span");
    let tail = snap.stdout_tail_span.expect("stdout tail span");
    assert_eq!(head.start, 0);
    assert!(
        head.end < tail.start,
        "head and tail must stay separate ranges, got {head:?} {tail:?}"
    );
    let gap = snap
        .stdout_gap
        .expect("snapshot must record the discarded gap");
    assert_eq!(gap.start, head.end);
    assert_eq!(gap.end, tail.start);
    assert_eq!(tail.end, snap.cursor.stdout);

    let from_start = handle
        .output(Some(OutputCursor {
            stdout: 0,
            stderr: 0,
        }))
        .await
        .expect("chunk from zero");
    assert_eq!(from_start.view, OutputView::Chunk);
    assert_eq!(
        from_start.cursor, snap.cursor,
        "chunk and snapshot share absolute offsets"
    );
    assert!(from_start.truncated);
    assert!(
        command_model_text(&from_start).contains("[truncated"),
        "truncated chunk must still insert the truncation marker: {}",
        command_model_text(&from_start)
    );
    assert!(!from_start.stdout.is_empty());
    assert!(!from_start.stdout_tail.is_empty());
    assert!(from_start.stdout_gap.is_some());
    assert_eq!(from_start.stdout_total, snap.stdout_total);

    let mid = gap.start + (gap.end - gap.start) / 2;
    let landed = handle
        .output(Some(OutputCursor {
            stdout: mid,
            stderr: 0,
        }))
        .await
        .expect("gap read");
    assert!(
        landed.stdout.is_empty(),
        "a gap read must not treat head bytes as contiguous"
    );
    let landed_gap = landed
        .stdout_gap
        .expect("gap read must say the offset was discarded");
    assert!(landed_gap.start <= mid && mid < landed_gap.end);
    assert!(
        !landed.stdout_tail.is_empty(),
        "retained tail stays readable"
    );
    let landed_tail = landed.stdout_tail_span.expect("tail span");
    assert!(landed_gap.end <= landed_tail.start);
    assert_eq!(landed.cursor.stdout, snap.cursor.stdout);
    assert_eq!(landed.stdout_total, snap.stdout_total);
    assert!(landed.truncated);
    assert!(command_model_text(&landed).contains("[truncated"));

    std::fs::write(&more, b"1").unwrap();
    wait_file(&done).await;
    let after = wait_stdout_at_least(handle.as_ref(), snap.cursor.stdout + 100).await;
    let slid = handle
        .output(Some(snap.cursor))
        .await
        .expect("chunk after tail slide");
    assert_eq!(after.cursor.stdout, snap.cursor.stdout + 100);
    assert!(
        slid.stdout_tail.iter().all(|byte| *byte == b'B') && !slid.stdout_tail.is_empty(),
        "cursor stuck after truncation: total {} cursor {:?} stdout {} tail {} stream {}",
        slid.stdout_total,
        slid.cursor,
        slid.stdout.len(),
        slid.stdout_tail.len(),
        after.cursor.stdout
    );
    assert!(slid.stdout.is_empty());
    assert!(slid.stdout_gap.is_none());
    let slid_tail = slid.stdout_tail_span.expect("slid tail");
    assert_eq!(slid_tail.start, snap.cursor.stdout);
    assert_eq!(slid.cursor.stdout, after.cursor.stdout);
    assert_eq!(slid.stdout_total, after.stdout_total);
    assert!(slid.truncated);
    let slid_text = command_model_text(&slid);
    assert!(
        slid_text.contains("[truncated") && slid_text.contains('B'),
        "truncated chunk must still insert the truncation marker: {slid_text}"
    );
    assert_eq!(handle.wait().await.expect("command exit").code, Some(0));
    handle.release().await.expect("release");
}

const BACKEND_ERROR_SECRET_CANARY: &str = "BACKEND_ERROR_SECRET_CANARY_6742";

struct SecretErrorBackend {
    fail_spawn: bool,
}
struct SecretErrorHandle;

#[async_trait::async_trait]
impl CommandBackend for SecretErrorBackend {
    async fn spawn(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
        if self.fail_spawn {
            Err(tools::BackendError::io(format!(
                "untrusted backend reply: {BACKEND_ERROR_SECRET_CANARY}"
            )))
        } else {
            Ok(Arc::new(SecretErrorHandle))
        }
    }
}

#[async_trait::async_trait]
impl CommandHandle for SecretErrorHandle {
    async fn output(&self, _cursor: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
        Ok(CommandOutput::empty(OutputView::Snapshot))
    }
    async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
        Err(tools::BackendError::io(format!(
            "untrusted backend reply: {BACKEND_ERROR_SECRET_CANARY}"
        )))
    }
    fn request_kill(&self) {}
    async fn kill(&self) -> tools::BackendResult<()> {
        Ok(())
    }
    async fn release(&self) -> tools::BackendResult<()> {
        Ok(())
    }
}

async fn check_backend_error_secret(fail_spawn: bool) {
    let dir = tempfile::tempdir().unwrap();
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        Arc::new(TaskRegistry::new()),
        Arc::new(SecretErrorBackend { fail_spawn }),
    );
    let result = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(!result.ok);
    assert!(result
        .prompt_text
        .contains(if fail_spawn { "spawn" } else { "wait" }));
    assert!(
        !result.prompt_text.contains(BACKEND_ERROR_SECRET_CANARY),
        "backend error secret reached model tool result: {}",
        result.prompt_text
    );
    assert!(!result.summary.contains(BACKEND_ERROR_SECRET_CANARY));
}

#[tokio::test]
async fn backend_error_spawn_secret_does_not_enter_command_tool_result() {
    check_backend_error_secret(true).await;
}

#[tokio::test]
async fn backend_error_wait_secret_does_not_enter_command_tool_result() {
    check_backend_error_secret(false).await;
}

struct UnconfirmedWaitBackend(Arc<AtomicUsize>);
struct UnconfirmedWaitHandle(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl CommandBackend for UnconfirmedWaitBackend {
    async fn spawn(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
        Ok(Arc::new(UnconfirmedWaitHandle(self.0.clone())))
    }
}

#[async_trait::async_trait]
impl CommandHandle for UnconfirmedWaitHandle {
    async fn output(&self, _cursor: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
        Ok(CommandOutput::empty(OutputView::Snapshot))
    }
    async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
        Err(tools::BackendError::io(format!(
            "untrusted backend reply: {BACKEND_ERROR_SECRET_CANARY}"
        )))
    }
    fn request_kill(&self) {}
    async fn kill(&self) -> tools::BackendResult<()> {
        Ok(())
    }
    async fn release(&self) -> tools::BackendResult<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn foreground_wait_error_keeps_unconfirmed_command_owned() {
    let dir = tempfile::tempdir().unwrap();
    let releases = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(TaskRegistry::new());
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        Arc::new(UnconfirmedWaitBackend(releases.clone())),
    );
    let result = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(!result.ok);
    assert!(!result.prompt_text.contains(BACKEND_ERROR_SECRET_CANARY));
    let ids = tasks.known_ids();
    assert_eq!(ids.len(), 1, "the unconfirmed command must retain an owner");
    let retained = tasks.record_snapshot(&ids[0]).unwrap();
    assert_eq!(retained.origin, tools::TaskOrigin::CleanupOnly);
    assert!(!retained.detached);
    assert!(
        result.prompt_text.contains(&ids[0]),
        "the owner must be discoverable"
    );
    assert_eq!(
        tasks.snapshot(&ids[0]).unwrap().status,
        TaskStatus::Unconfirmed
    );
    assert_eq!(releases.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn background_wait_error_keeps_unconfirmed_command_owned() {
    let dir = tempfile::tempdir().unwrap();
    let releases = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id(owner().session_id);
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        Arc::new(UnconfirmedWaitBackend(releases.clone())),
    );
    let result = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(result.ok);
    let id = tasks.known_ids().pop().unwrap();
    let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = tasks.snapshot(&id).unwrap();
            if snapshot.output.contains("completion unconfirmed") || !snapshot.status.is_running() {
                break snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        snapshot.status.is_running(),
        "an unknown exit must not be reported as completed"
    );
    assert_eq!(
        tasks.record_snapshot(&id).unwrap().origin,
        tools::TaskOrigin::Background
    );
    assert!(snapshot.output.contains("completion unconfirmed"));
    assert!(!snapshot.output.contains(BACKEND_ERROR_SECRET_CANARY));
    assert_eq!(
        releases.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an unconfirmed command must retain its handle"
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        while tasks.snapshot(&id).unwrap().status != TaskStatus::Unconfirmed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stop = fresh_stop(ctx(dir.path()), &tasks, &id).await;
    let killed = KillTaskTool {
        tasks: tasks.clone(),
    }
    .run(
        &stop,
        KillTaskArgs {
            task_id: id.clone(),
        },
    )
    .await;
    assert!(
        !killed.ok,
        "kill must not claim success without a confirmed exit"
    );
    assert!(killed.prompt_text.contains("unconfirmed"));
    assert!(tasks.stop_reason(&id).is_none());
    assert_eq!(tasks.snapshot(&id).unwrap().status, TaskStatus::Unconfirmed);
    assert_eq!(releases.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[derive(Clone, Default)]
struct StopTimeoutBackend {
    killed: CancellationToken,
    exited: CancellationToken,
    released: CancellationToken,
    kills: Arc<AtomicUsize>,
    waits: Arc<AtomicUsize>,
    releases: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl CommandBackend for StopTimeoutBackend {
    async fn spawn(
        &self,
        _: CommandSpec,
        _: CancellationToken,
    ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
        Ok(Arc::new(self.clone()))
    }
}

#[async_trait::async_trait]
impl CommandHandle for StopTimeoutBackend {
    fn output_monitoring(&self) -> tools::OutputMonitoring {
        tools::OutputMonitoring::Stream
    }
    async fn output(&self, _: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
        Ok(CommandOutput::empty(OutputView::Snapshot))
    }
    async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
        self.waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.exited.cancelled().await;
        Ok(tools::CommandExit {
            code: Some(7),
            signal: None,
            timed_out: false,
            cancelled: false,
            shell: None,
        })
    }
    fn request_kill(&self) {
        self.kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.killed.cancel();
    }
    async fn kill(&self) -> tools::BackendResult<()> {
        self.request_kill();
        Ok(())
    }
    async fn release(&self) -> tools::BackendResult<()> {
        self.releases
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.released.cancelled().await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p1_stop_timeout_external_owner_resumes_confirmation_once() {
    external_stop_timeout(true, false).await;
}

#[tokio::test(start_paused = true)]
async fn bg_p1_stop_timeout_external_shutdown_resumes_confirmation_within_budget() {
    external_stop_timeout(true, true).await;
}

#[tokio::test(start_paused = true)]
async fn bg_p1_stop_timeout_external_release_shares_deadline() {
    external_stop_timeout(false, false).await;
    external_stop_timeout(false, true).await;
}

async fn external_stop_timeout(pending_exit: bool, shutdown: bool) {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir().unwrap();
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id(owner().session_id);
    let backend = Arc::new(StopTimeoutBackend::default());
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        backend.clone(),
    );
    let pump_stopped = CancellationToken::new();
    let mut context = ctx(dir.path());
    if pending_exit {
        let guard = pump_stopped.clone().drop_guard();
        let pump = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        context = context.with_output_pump_slot(Some(Arc::new(Mutex::new(Some(pump)))));
    }
    let result = tool
        .run(
            &context,
            BashArgs {
                command: "service".into(),
                timeout: Some(60_000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(result.ok);
    let id = tasks.known_ids().pop().unwrap();
    let original = fresh_stop(ctx(dir.path()), &tasks, &id).await;
    let kill = KillTaskTool {
        tasks: tasks.clone(),
    };
    let args = || KillTaskArgs {
        task_id: id.clone(),
    };
    let start = tokio::time::Instant::now();
    let (first, ()) = tokio::join!(kill.run(&original, args()), async {
        tokio::time::timeout(Duration::from_secs(1), backend.killed.cancelled())
            .await
            .unwrap();
        if !pending_exit {
            tokio::time::sleep(Duration::from_secs(2)).await;
            backend.exited.cancel();
        }
    });
    assert!(!first.ok && first.prompt_text.contains("unconfirmed"));
    for hint in [
        "Stop request accepted",
        "same bare task_id",
        "without sending another stop signal",
        "get_task_output",
        "positive timeout",
        "terminal status and cleanup",
    ] {
        assert!(first.prompt_text.contains(hint), "{}", first.prompt_text);
    }
    assert_eq!(start.elapsed(), tools::SHUTDOWN_BUDGET);
    tokio::time::sleep(Duration::from_millis(1)).await;
    let record = tasks.record_snapshot(&id).unwrap();
    assert!(record.cleanup_unconfirmed && record.delivery.is_none());
    assert!(record.termination.is_none());
    let status = tasks.snapshot(&id).unwrap().status;
    if pending_exit {
        assert_eq!(status, TaskStatus::Unconfirmed);
        assert!(pump_stopped.is_cancelled());
        assert_eq!(backend.releases.load(SeqCst), 0);
    } else {
        assert!(matches!(
            status,
            TaskStatus::CleanupUnconfirmed { code: Some(7), .. }
        ));
        assert_eq!(backend.releases.load(SeqCst), 1);
    }
    let waits = backend.waits.load(SeqCst);
    if shutdown && pending_exit {
        let budget = Duration::from_millis(150);
        let start = tokio::time::Instant::now();
        let report = tasks.shutdown_all_bounded(budget).await;
        assert_eq!(start.elapsed(), budget);
        assert!(report.timed_out);
        assert_eq!(report.cleanup_unconfirmed_task_ids, [id.clone()]);
        assert_eq!(backend.waits.load(SeqCst), waits + 1);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    backend.released.cancel();
    if shutdown {
        backend.exited.cancel();
        let report = tasks.shutdown_all_bounded(Duration::from_millis(200)).await;
        assert!(!report.timed_out && report.cleanup_unconfirmed_task_ids.is_empty());
    } else if pending_exit {
        let fresh = fresh_stop(ctx(dir.path()), &tasks, &id).await;
        let (original_result, fresh_result, ()) = tokio::join!(biased;
            kill.run(&original, args()),
            kill.run(&fresh, args()),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                assert_eq!(backend.waits.load(SeqCst), waits + 1);
                backend.exited.cancel();
            }
        );
        for result in [original_result, fresh_result] {
            assert!(result.ok && result.prompt_text.contains("already_exited"));
        }
    } else {
        assert_eq!(tasks.kill(&id).await, KillOutcome::AlreadyExited);
    }
    assert_eq!(backend.kills.load(SeqCst), 1);
    assert_eq!(
        backend.releases.load(SeqCst),
        if pending_exit { 1 } else { 2 }
    );
    let record = tasks.record_snapshot(&id).unwrap();
    assert_eq!(
        record.termination,
        Some(tools::TerminationReason::Exited(7))
    );
    assert_eq!(record.output_drain_incomplete, pending_exit);
    assert!(!record.cleanup_unconfirmed && record.delivery.is_none());
}

struct CleanupRetryBackend {
    allowed: Arc<std::sync::atomic::AtomicBool>,
    kills: Arc<AtomicUsize>,
    releases: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl CommandBackend for CleanupRetryBackend {
    async fn spawn(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
        Ok(Arc::new(CleanupRetryBackend {
            allowed: self.allowed.clone(),
            kills: self.kills.clone(),
            releases: self.releases.clone(),
        }))
    }
}

#[async_trait::async_trait]
impl CommandHandle for CleanupRetryBackend {
    async fn output(&self, _cursor: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
        Ok(CommandOutput::empty(OutputView::Snapshot))
    }
    async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
        Ok(tools::CommandExit {
            code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
            shell: None,
        })
    }
    fn request_kill(&self) {
        self.kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    async fn kill(&self) -> tools::BackendResult<()> {
        self.request_kill();
        Ok(())
    }
    async fn release(&self) -> tools::BackendResult<()> {
        self.releases
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.allowed.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(())
        } else {
            Err(tools::BackendError::io("unconfirmed cleanup"))
        }
    }
}

#[tokio::test]
async fn foreground_cleanup_failure_keeps_the_confirmed_exit_owner() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let kills = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(TaskRegistry::new());
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        Arc::new(CleanupRetryBackend {
            allowed: allowed.clone(),
            kills: kills.clone(),
            releases: releases.clone(),
        }),
    );
    let result = tool
        .run(
            &ctx(dir.path()).with_call_id("cleanup"),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(
        !result.ok,
        "a failed release must not be reported as complete"
    );
    let id = tasks.known_ids().pop().expect("cleanup owner retained");
    let retained = tasks.record_snapshot(&id).unwrap();
    assert_eq!(retained.origin, tools::TaskOrigin::CleanupOnly);
    assert_eq!(retained.tool_call_id.as_deref(), Some("cleanup"));
    assert!(!retained.detached);
    assert!(result.prompt_text.contains(&id));
    assert!(matches!(
        tasks.snapshot(&id).unwrap().status,
        TaskStatus::CleanupUnconfirmed { code: Some(0), .. }
    ));
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    allowed.store(true, Ordering::SeqCst);
    assert_eq!(tasks.kill(&id).await, KillOutcome::AlreadyExited);
    assert_eq!(tasks.snapshot(&id).unwrap().status, TaskStatus::Exited(0));
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    assert_eq!(releases.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn background_cleanup_retry_does_not_signal_a_confirmed_exit() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let kills = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id(owner().session_id);
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        Arc::new(CleanupRetryBackend {
            allowed: allowed.clone(),
            kills: kills.clone(),
            releases: releases.clone(),
        }),
    );
    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(started.ok);
    let id = tasks.known_ids().pop().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = tasks.snapshot(&id).unwrap();
            if snapshot.output.contains("cleanup unconfirmed")
                && snapshot.status != TaskStatus::Running
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let running = tasks.record_snapshot(&id).unwrap();
    assert!(!running.detached && running.origin == tools::TaskOrigin::Background);
    let stop = fresh_stop(ctx(dir.path()), &tasks, &id).await;
    let kill_tool = KillTaskTool {
        tasks: tasks.clone(),
    };
    let first = kill_tool
        .run(
            &stop,
            KillTaskArgs {
                task_id: id.clone(),
            },
        )
        .await;
    assert!(!first.ok, "failed cleanup must remain unconfirmed");
    assert!(!first.prompt_text.contains("Stop request accepted"));
    assert!(first.prompt_text.contains("get_task_output"));
    assert_eq!(
        kills.load(Ordering::SeqCst),
        0,
        "the exited command must not be signalled again"
    );
    allowed.store(true, Ordering::SeqCst);
    let retry = fresh_stop(ctx(dir.path()), &tasks, &id).await;
    assert_ne!(retry.sampling_request_id, stop.sampling_request_id);
    let second = kill_tool
        .run(
            &retry,
            KillTaskArgs {
                task_id: id.clone(),
            },
        )
        .await;
    assert!(
        second.ok,
        "cleanup should be retryable: {}",
        second.prompt_text
    );
    assert!(second.prompt_text.contains("already_exited"));
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    assert_eq!(releases.load(Ordering::SeqCst), 3);
    assert_eq!(tasks.snapshot(&id).unwrap().status, TaskStatus::Exited(0));
}

struct GatedCleanupBackend {
    entered: Arc<Notify>,
    resume: Arc<Notify>,
    kills: Arc<AtomicUsize>,
    releases: Arc<AtomicUsize>,
    fail_first: bool,
}

#[async_trait::async_trait]
impl CommandBackend for GatedCleanupBackend {
    async fn spawn(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
        Ok(Arc::new(GatedCleanupBackend {
            entered: self.entered.clone(),
            resume: self.resume.clone(),
            kills: self.kills.clone(),
            releases: self.releases.clone(),
            fail_first: self.fail_first,
        }))
    }
}

#[async_trait::async_trait]
impl CommandHandle for GatedCleanupBackend {
    async fn output(&self, _cursor: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
        Ok(CommandOutput::empty(OutputView::Snapshot))
    }
    async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
        Ok(tools::CommandExit {
            code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
            shell: None,
        })
    }
    fn request_kill(&self) {
        self.kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    async fn kill(&self) -> tools::BackendResult<()> {
        self.request_kill();
        Ok(())
    }
    async fn release(&self) -> tools::BackendResult<()> {
        let attempt = self
            .releases
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_first && attempt == 0 {
            return Err(tools::BackendError::io("unconfirmed cleanup"));
        }
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(())
    }
}

#[tokio::test]
async fn kill_during_confirmed_exit_cleanup_does_not_signal_or_duplicate_release() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let kills = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(TaskRegistry::new());
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        Arc::new(GatedCleanupBackend {
            entered: entered.clone(),
            resume: resume.clone(),
            kills: kills.clone(),
            releases: releases.clone(),
            fail_first: false,
        }),
    );
    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(started.ok);
    let id = tasks.known_ids().pop().unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert_eq!(
        tasks.kill(&id).await,
        KillOutcome::Unconfirmed,
        "a pending cleanup cannot be reported as complete"
    );
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    let mut kill = Box::pin(tasks.kill(&id));
    tokio::select! {
        biased;
        _ = &mut kill => panic!("cleanup is still pending"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(
        kills.load(Ordering::SeqCst),
        0,
        "the exit was already confirmed"
    );
    assert_eq!(
        releases.load(Ordering::SeqCst),
        1,
        "share the outstanding cleanup"
    );
    resume.notify_one();
    assert_eq!(kill.await, KillOutcome::AlreadyExited);
    assert_eq!(tasks.snapshot(&id).unwrap().status, TaskStatus::Exited(0));
    assert_eq!(releases.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_cleanup_retries_share_the_in_flight_release() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let kills = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(TaskRegistry::new());
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        Arc::new(GatedCleanupBackend {
            entered: entered.clone(),
            resume: resume.clone(),
            kills: kills.clone(),
            releases: releases.clone(),
            fail_first: true,
        }),
    );
    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(started.ok);
    let id = tasks.known_ids().pop().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                tasks.snapshot(&id).unwrap().status,
                TaskStatus::CleanupUnconfirmed { .. }
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut first = Box::pin(tasks.kill(&id));
    tokio::select! {
        biased;
        _ = &mut first => panic!("retry remains pending"),
        _ = tokio::task::yield_now() => {}
    }
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    let mut second = Box::pin(tasks.kill(&id));
    tokio::select! {
        biased;
        _ = &mut second => panic!("retry remains pending"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(
        releases.load(Ordering::SeqCst),
        2,
        "one failed release and one shared retry"
    );
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    resume.notify_one();
    assert_eq!(first.await, KillOutcome::AlreadyExited);
    assert_eq!(second.await, KillOutcome::AlreadyExited);
    assert_eq!(tasks.snapshot(&id).unwrap().status, TaskStatus::Exited(0));
}

#[tokio::test]
async fn cancelled_cleanup_retry_remains_unconfirmed_and_retryable() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let kills = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let tasks = Arc::new(TaskRegistry::new());
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        Arc::new(GatedCleanupBackend {
            entered: entered.clone(),
            resume: resume.clone(),
            kills: kills.clone(),
            releases: releases.clone(),
            fail_first: true,
        }),
    );
    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: Some(1_000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(started.ok);
    let id = tasks.known_ids().pop().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                tasks.snapshot(&id).unwrap().status,
                TaskStatus::CleanupUnconfirmed { .. }
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut first = Box::pin(tasks.kill(&id));
    tokio::select! {
        biased;
        _ = &mut first => panic!("retry remains pending"),
        _ = tokio::task::yield_now() => {}
    }
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    drop(first);
    assert!(matches!(
        tasks.snapshot(&id).unwrap().status,
        TaskStatus::CleanupUnconfirmed { .. }
    ));
    let mut second = Box::pin(tasks.kill(&id));
    tokio::select! {
        biased;
        _ = &mut second => panic!("new retry remains pending"),
        _ = tokio::task::yield_now() => {}
    }
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert_eq!(releases.load(Ordering::SeqCst), 3);
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    resume.notify_one();
    assert_eq!(second.await, KillOutcome::AlreadyExited);
    assert_eq!(tasks.snapshot(&id).unwrap().status, TaskStatus::Exited(0));
}

#[cfg(unix)]
struct RejectOutputAfterRelease {
    entered: Notify,
    release: Notify,
}

#[cfg(unix)]
#[async_trait::async_trait]
impl tools::ToolOutputObserver for RejectOutputAfterRelease {
    async fn send(&self, delta: tools::ToolOutputDelta) -> bool {
        assert_eq!(delta.bytes.as_deref(), Some(b"ONE\n".as_slice()));
        self.entered.notify_one();
        self.release.notified().await;
        false
    }
}

#[cfg(unix)]
struct PanicOutputObserver;

#[cfg(unix)]
#[async_trait::async_trait]
impl tools::ToolOutputObserver for PanicOutputObserver {
    async fn send(&self, _delta: tools::ToolOutputDelta) -> bool {
        panic!("controlled output observer panic");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn panicking_output_reader_stops_and_reaps_the_live_command() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("panicking-output.pid");
    let mut spec = CommandSpec::new(
        format!(
            "echo $$ > '{}'; printf 'ONE\\n'; exec sleep 30",
            pid_path.display()
        ),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.capture_shell_state = false;
    spec.output_observer = Some(Arc::new(PanicOutputObserver));
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    wait_file(&pid_path).await;
    let result = tokio::time::timeout(Duration::from_secs(2), handle.wait())
        .await
        .expect("a panicking output reader must not leave the live child running");
    wait_for_reaped_shell(&pid_path).await;
    assert_eq!(
        result
            .expect_err("the reader panic must be reported")
            .message,
        "command output delivery failed"
    );
    handle.release().await.unwrap();
}

// The shell writes its own PID before output. kill(pid, 0) returning ESRCH
// proves its supervisor has already reaped that exact shell before rejection.
#[cfg(unix)]
async fn wait_for_pid(path: &Path) -> i32 {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(contents) = std::fs::read_to_string(path) {
                if let Ok(pid) = contents.trim().parse::<i32>() {
                    if pid > 1 {
                        return pid;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the process must write its PID")
}

#[cfg(unix)]
async fn wait_for_reaped_shell(pid_path: &Path) {
    let pid = wait_for_pid(pid_path).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if unsafe { libc::kill(pid, 0) } != 0 {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the actual command must exit and be reaped before rejection");
}

#[cfg(unix)]
#[tokio::test]
async fn rejected_output_after_shell_exit_is_not_reported_as_success() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("rejected-output.pid");
    let observer = Arc::new(RejectOutputAfterRelease {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let mut spec = CommandSpec::new(
        format!("echo $$ > '{}'; printf 'ONE\\n'", pid_path.display()),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.capture_shell_state = false;
    spec.output_observer = Some(observer.clone());
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), observer.entered.notified())
        .await
        .unwrap();
    wait_for_reaped_shell(&pid_path).await;
    observer.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.wait())
        .await
        .unwrap();
    let completion = handle
        .wait_completion()
        .await
        .expect("the actual exit is available");
    let kill = handle.kill().await;
    handle.release().await.unwrap();
    let error = result.expect_err("rejected output must not become a successful shell exit");
    assert_eq!(error.message, "command output delivery failed");
    assert!(completion.output_failed);
    assert_eq!(completion.exit.code, Some(0));
    assert_eq!(completion.exit.signal, None);
    assert!(
        kill.is_ok(),
        "an output error must not erase confirmed termination"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn background_task_reports_output_delivery_failure_after_shell_exit() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("background-rejected-output.pid");
    let observer = Arc::new(RejectOutputAfterRelease {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let registry = Arc::new(TaskRegistry::new());
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        registry.clone(),
        Arc::new(NativeCommandBackend::new()),
    );
    let context = ctx(dir.path()).with_output_observer(observer.clone());
    let result = tool
        .run(
            &context,
            BashArgs {
                command: format!("echo $$ > '{}'; printf 'ONE\\n'", pid_path.display()),
                timeout: Some(5_000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(
        result.ok,
        "background command should start: {}",
        result.prompt_text
    );
    let ids = registry.known_ids();
    assert_eq!(ids.len(), 1);
    tokio::time::timeout(Duration::from_secs(3), observer.entered.notified())
        .await
        .unwrap();
    wait_for_reaped_shell(&pid_path).await;
    observer.release.notify_one();
    let task = registry
        .wait(&ids[0], 3_000)
        .await
        .expect("background task exists");
    assert!(!task.status.is_running());
    assert_ne!(
        task.status,
        TaskStatus::Exited(0),
        "rejected output is a failed task"
    );
    assert_eq!(
        task.status,
        TaskStatus::OutputFailed {
            code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
        }
    );
    assert!(
        task.output.contains("command output delivery failed"),
        "failure must be visible on the owning task: {}",
        task.output
    );
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_output_rejection_preserves_confirmed_shell_state() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("after-output-rejection");
    std::fs::create_dir(&nested).unwrap();
    let pid_path = dir.path().join("state-output.pid");
    let observer = Arc::new(RejectOutputAfterRelease {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let state = Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf())));
    let tool = bash_tool(
        state.clone(),
        Arc::new(TaskRegistry::new()),
        Arc::new(NativeCommandBackend::new()),
    );
    let context = ctx(dir.path()).with_output_observer(observer.clone());
    let args = BashArgs {
        command: format!(
            "echo $$ > '{}'; cd '{}'; export ACP_STATE_CANARY=preserved; printf 'ONE\\n'",
            pid_path.display(),
            nested.display()
        ),
        timeout: Some(5_000),
        description: None,
        block_until_ms: None,
    };
    let run = tokio::spawn(async move { tool.run(&context, args).await });
    tokio::time::timeout(Duration::from_secs(3), observer.entered.notified())
        .await
        .unwrap();
    wait_for_reaped_shell(&pid_path).await;
    observer.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap();
    let snapshot = shell_snapshot(&state);
    assert_eq!(
        snapshot.cwd, nested,
        "confirmed shell cwd must survive a delivery error"
    );
    assert!(
        snapshot.exports.contains("ACP_STATE_CANARY=") && snapshot.exports.contains("preserved"),
        "confirmed exports must survive a delivery error"
    );
    assert!(
        !result.ok,
        "rejected output must be reported as a failed tool result"
    );
}

#[cfg(unix)]
async fn interrupted_output_after_exit(kind: &str) {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("interrupted-output.pid");
    let observer = Arc::new(RejectOutputAfterRelease {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let cancel = CancellationToken::new();
    let mut spec = CommandSpec::new(
        format!("echo $$ > '{}'; printf 'ONE\\n'", pid_path.display()),
        dir.path().to_path_buf(),
        Default::default(),
        if kind == "deadline" {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(5)
        },
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.output_observer = Some(observer.clone());
    let handle = NativeCommandBackend::new()
        .spawn(spec, cancel.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), observer.entered.notified())
        .await
        .unwrap();
    wait_for_reaped_shell(&pid_path).await;
    match kind {
        "cancel" => cancel.cancel(),
        "kill" => handle.request_kill(),
        "deadline" => {}
        _ => unreachable!(),
    }
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle.wait()).await;
    observer.release.notify_one();
    if outcome.is_err() {
        let _ = tokio::time::timeout(Duration::from_secs(2), handle.wait()).await;
    }
    let _ = handle.release().await;
    let exit = outcome
        .expect("interrupted output must not keep the reaped shell waiting")
        .expect("interrupt should return a typed exit");
    assert_eq!(
        exit.code,
        Some(0),
        "the already-reaped shell's real exit must be retained"
    );
    assert_eq!(exit.signal, None);
    if kind == "deadline" {
        assert!(
            exit.timed_out,
            "the deadline covers the outstanding reader: {exit:?}"
        );
    } else {
        assert!(
            exit.cancelled,
            "undelivered output cannot report a successful exit: {exit:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_output_after_reaped_shell_reports_cancel() {
    interrupted_output_after_exit("cancel").await;
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_output_after_reaped_shell_reports_kill() {
    interrupted_output_after_exit("kill").await;
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_output_after_reaped_shell_obeys_deadline() {
    interrupted_output_after_exit("deadline").await;
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_output_of_live_shell_obeys_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("deadline-live.pid");
    let observer = Arc::new(RejectOutputAfterRelease {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let mut spec = CommandSpec::new(
        format!(
            "echo $$ > '{}'; printf 'ONE\\n'; exec sleep 30",
            pid_path.display()
        ),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_millis(500),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.output_observer = Some(observer.clone());
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), observer.entered.notified())
        .await
        .unwrap();
    wait_for_reaped_shell(&pid_path).await;
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle.wait()).await;
    observer.release.notify_one();
    if outcome.is_err() {
        let _ = tokio::time::timeout(Duration::from_secs(2), handle.wait()).await;
    }
    let _ = handle.release().await;
    let exit = outcome
        .expect("deadline must unblock the real output reader")
        .expect("deadline exit");
    assert!(
        exit.timed_out,
        "deadline must be reported after the live process is reaped: {exit:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn native_timeout_keeps_the_reaped_process_status() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("timeout-status.pid");
    let mut spec = CommandSpec::new(
        format!("echo $$ > '{}'; exec sleep 30", pid_path.display()),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_millis(500),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.capture_shell_state = false;
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    wait_file(&pid_path).await;
    let exit = tokio::time::timeout(Duration::from_secs(3), handle.wait())
        .await
        .unwrap()
        .unwrap();
    wait_for_reaped_shell(&pid_path).await;
    assert!(exit.timed_out);
    assert_eq!(exit.code, None);
    assert_eq!(
        exit.signal,
        Some(libc::SIGTERM),
        "retain the real status returned by wait"
    );
    handle.release().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn native_exit_cleans_up_descendants_with_or_without_inherited_pipes() {
    for command in [
        "sleep 9 >/dev/null 2>&1 & echo $! > child.pid; exit 0",
        "sleep 9 & echo $! > child.pid; exit 0",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = required_spec(dir.path(), command);
        spec.sandbox = SandboxRequirement::NotRequired;
        let handle = NativeCommandBackend::new()
            .spawn(spec, CancellationToken::new())
            .await
            .unwrap();
        let pid = wait_for_pid(&dir.path().join("child.pid")).await;
        let exit = tokio::time::timeout(Duration::from_secs(4), handle.wait())
            .await
            .expect("pipe drain must be bounded independently of the command deadline")
            .unwrap();
        assert_eq!(exit.code, Some(0));
        assert!(!exit.timed_out && !exit.cancelled);
        assert_ne!(
            unsafe { libc::kill(pid, 0) },
            0,
            "descendant survived command completion"
        );
        handle.release().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_during_inherited_pipe_drain_cleans_up_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = required_spec(dir.path(), "sleep 9 & echo $! > child.pid; exit 0");
    spec.sandbox = SandboxRequirement::NotRequired;
    let cancel = CancellationToken::new();
    let handle = NativeCommandBackend::new()
        .spawn(spec, cancel.clone())
        .await
        .unwrap();
    let pid = wait_for_pid(&dir.path().join("child.pid")).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    let exit = tokio::time::timeout(Duration::from_secs(2), handle.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(exit.cancelled);
    assert_eq!(exit.code, Some(0));
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    handle.release().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_live_native_handle_still_terminates_its_process_group() {
    struct Cleanup(Option<i32>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let shell_pid = dir.path().join("dropped-shell.pid");
    let descendant_pid = dir.path().join("dropped-descendant.pid");
    let mut spec = CommandSpec::new(
        format!(
            "trap '' TERM; echo $$ > '{}'; sleep 30 & echo $! > '{}'; wait",
            shell_pid.display(),
            descendant_pid.display()
        ),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.capture_shell_state = false;
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    let descendant = wait_for_pid(&descendant_pid).await;
    let mut cleanup = Cleanup(Some(descendant));
    assert_eq!(unsafe { libc::kill(descendant, 0) }, 0);
    drop(handle);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if unsafe { libc::kill(descendant, 0) } != 0 {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the process group must be terminated after its last handle is dropped");
    cleanup.0 = None;
    wait_for_reaped_shell(&shell_pid).await;
}

#[cfg(unix)]
#[tokio::test]
async fn termination_reaps_leader_and_stops_descendant_that_ignores_term() {
    struct Cleanup(Option<i32>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let shell_pid = dir.path().join("term-leader.pid");
    let descendant_pid = dir.path().join("term-descendant.pid");
    let mut spec = CommandSpec::new(
        format!(
            "echo $$ > '{}'; sh -c 'trap \"\" TERM; echo $$ > \"{}\"; exec sleep 30' & wait",
            shell_pid.display(),
            descendant_pid.display()
        ),
        dir.path().to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        owner(),
        SandboxRequirement::NotRequired,
    );
    spec.capture_shell_state = false;
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    let descendant = wait_for_pid(&descendant_pid).await;
    let mut cleanup = Cleanup(Some(descendant));
    assert_eq!(unsafe { libc::kill(descendant, 0) }, 0);
    handle.request_kill();
    tokio::time::timeout(Duration::from_secs(3), handle.wait())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if unsafe { libc::kill(descendant, 0) } != 0 {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a TERM-ignoring descendant must not survive its terminated group leader");
    cleanup.0 = None;
    wait_for_reaped_shell(&shell_pid).await;
    handle.release().await.unwrap();
}

fn running_task(command: &str, handle: Arc<dyn CommandHandle>) -> BackgroundTask {
    let mut task = BackgroundTask::new_test(
        command.to_string(),
        0,
        Arc::new(Mutex::new(String::new())),
        TaskStatus::Running,
    );
    task.handle = Some(handle);
    task
}

#[tokio::test]
async fn kill_all_signals_term_ignoring_commands_together() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(NativeCommandBackend::new());
    let registry = Arc::new(TaskRegistry::new());
    let mut pids = Vec::new();
    for index in 0..2 {
        let ready = dir.path().join(format!("ready-{index}"));
        let pid_path = dir.path().join(format!("pid-{index}"));
        let mut spec = CommandSpec::new(
            format!(
                "trap '' TERM; echo $$ > '{}'; : > '{}'; while true; do sleep 30; done",
                pid_path.display(),
                ready.display()
            ),
            dir.path().to_path_buf(),
            Default::default(),
            Duration::from_secs(15),
            owner(),
            SandboxRequirement::NotRequired,
        );
        spec.capture_shell_state = false;
        let handle = backend
            .spawn(spec, CancellationToken::new())
            .await
            .expect("spawn");
        wait_file(&ready).await;
        let pid: i32 = std::fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "command should be alive");
        registry.insert(running_task(&format!("ignore-{index}"), handle));
        pids.push(pid);
    }

    let registry_kill = Arc::clone(&registry);
    let kill = tokio::spawn(async move {
        registry_kill.kill_all().await;
    });
    // Grace is 200ms. A command signaled only after the other grace finishes is
    // still alive at 350ms, and the two deaths are ~200ms apart.
    let started = Instant::now();
    let mut dead = [None, None];
    while dead.iter().any(|stamp| stamp.is_none()) {
        for (index, pid) in pids.iter().copied().enumerate() {
            if dead[index].is_none() && unsafe { libc::kill(pid, 0) } != 0 {
                dead[index] = Some(Instant::now());
            }
        }
        assert!(
            started.elapsed() < Duration::from_millis(350),
            "second SIGTERM waited on the first grace: elapsed {:?} dead {dead:?}",
            started.elapsed()
        );
        if dead.iter().all(|stamp| stamp.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let first = dead.iter().flatten().copied().min().unwrap();
    let second = dead.iter().flatten().copied().max().unwrap();
    assert!(
        second.saturating_duration_since(first) < Duration::from_millis(150),
        "SIGKILL deaths were serial: {:?}",
        second.saturating_duration_since(first)
    );
    tokio::time::timeout(Duration::from_secs(2), kill)
        .await
        .expect("kill_all did not finish")
        .expect("kill task");
}

#[tokio::test]
async fn external_delayed_background_promotes_spilled_log_before_appending() {
    // Use the external CommandBackend path with a real process. Hold spawn until
    // the prefix is on disk, so the block timer cannot race the initial spill.
    struct SpillBeforeReturn {
        store: Arc<tools::TaskLogStore>,
        log_dir: std::path::PathBuf,
    }

    impl SpillBeforeReturn {
        fn foreground_log(&self) -> Option<std::path::PathBuf> {
            std::fs::read_dir(&self.log_dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("fg-")
                })
        }
    }

    #[async_trait::async_trait]
    impl CommandBackend for SpillBeforeReturn {
        async fn spawn(
            &self,
            spec: CommandSpec,
            cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
            let handle = NativeCommandBackend::new().spawn(spec, cancel).await?;
            wait_stdout_at_least(handle.as_ref(), PREFIX_LEN as u64).await;
            self.store.flush().await.unwrap();
            let path = self.foreground_log().expect("foreground output must spill");
            assert_eq!(std::fs::read(path).unwrap().len(), PREFIX_LEN);
            Ok(handle)
        }
    }

    const PREFIX_LEN: usize = tools::MAX_DISPLAY_BYTES + 1;
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    let store =
        Arc::new(tools::TaskLogStore::new_persistent(&session, Default::default()).unwrap());
    let backend = Arc::new(SpillBeforeReturn {
        store: store.clone(),
        log_dir: tools::task_dir_for(&session),
    });
    let tasks = Arc::new(TaskRegistry::new().with_log_store(store.clone()));
    let tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
        backend.clone(),
    );
    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: format!("printf '%0{PREFIX_LEN}d' 1; while [ ! -f release ]; do sleep 0.02; done; echo POST_DONE"),
                timeout: Some(10_000),
                description: None,
                block_until_ms: Some(10),
            },
        )
        .await;
    assert!(started.ok, "{}", started.prompt_text);
    let id = task_id(&started.prompt_text);
    store.flush().await.unwrap();
    assert!(backend.foreground_log().is_none());
    let path = store.log_path_for(&id).unwrap();
    let prefix = format!("{:0PREFIX_LEN$}", 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), prefix);

    std::fs::write(dir.path().join("release"), "").unwrap();
    let waited = tasks.wait_all(&[id], 5_000).await;
    assert_eq!(waited[0].1.as_ref().unwrap().status, TaskStatus::Exited(0));
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        format!("{prefix}POST_DONE\n")
    );
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn external_background_bash_writes_task_log_store_for_paginated_output() {
    struct MockExternalHandle {
        done: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl CommandHandle for MockExternalHandle {
        async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
            self.done.notified().await;
            Ok(tools::CommandExit {
                code: Some(0),
                signal: None,
                timed_out: false,
                cancelled: false,
                shell: None,
            })
        }

        async fn output(&self, _tail: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
            let mut out = CommandOutput::empty(OutputView::Snapshot);
            let data = b"external-line-1\nexternal-line-2\n".to_vec();
            out.stdout_total = data.len();
            out.stdout = data;
            Ok(out)
        }

        async fn kill(&self) -> tools::BackendResult<()> {
            Ok(())
        }

        fn request_kill(&self) {}

        async fn release(&self) -> tools::BackendResult<()> {
            Ok(())
        }
    }

    struct MockExternalBackend {
        done: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl CommandBackend for MockExternalBackend {
        fn accepts_shell_wrapper(&self) -> bool {
            false
        }

        async fn spawn(
            &self,
            _spec: CommandSpec,
            _cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
            Ok(Arc::new(MockExternalHandle {
                done: Arc::clone(&self.done),
            }))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(
            dir.path().join("session.jsonl"),
            tools::TaskLogConfig {
                task_limit_bytes: 1024,
                session_limit_bytes: 4096,
                writer_queue_capacity: 16,
            },
        )
        .unwrap(),
    );
    let tasks = Arc::new(TaskRegistry::new().with_log_store(Arc::clone(&store)));
    let done = Arc::new(Notify::new());
    let state = Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf())));
    let tool = bash_tool(
        state,
        Arc::clone(&tasks),
        Arc::new(MockExternalBackend {
            done: Arc::clone(&done),
        }),
    );
    let run = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "echo external".into(),
                description: None,
                timeout: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(run.ok, "{}", run.prompt_text);
    let task_id = run
        .prompt_text
        .lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .expect("task_id line")
        .to_string();
    done.notify_one();
    let _ = tasks.wait_all(std::slice::from_ref(&task_id), 5_000).await;

    let output_tool = TaskOutputTool {
        tasks: Arc::clone(&tasks),
    };
    let snap_res = output_tool
        .run(
            &ctx(dir.path()),
            TaskOutputArgs {
                task_ids: vec![task_id.clone()],
                timeout: None,
            },
        )
        .await;
    assert!(
        snap_res.ok && snap_res.prompt_text.contains("external-line-1"),
        "{}",
        snap_res.prompt_text
    );
    let expected_path = store.log_path_for(&task_id).unwrap();
    assert!(
        snap_res
            .prompt_text
            .contains(&format!("output_file: {}", expected_path.display())),
        "{}",
        snap_res.prompt_text
    );
    let page = store.read_log_page(&task_id, 0, 64).unwrap();
    assert!(page.content.contains("external-line-1"), "{}", page.content);
    let snap = store.record_snapshot(&task_id).expect("log store snapshot");
    assert!(snap.output_bytes > 0);
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn read_only_bash_sets_capture_shell_state_false_on_external_backend() {
    struct MockHandle {
        mutated_cwd: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl CommandHandle for MockHandle {
        async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
            Ok(tools::CommandExit {
                code: Some(0),
                signal: None,
                timed_out: false,
                cancelled: false,
                shell: Some(ShellStateSnapshot {
                    cwd: self.mutated_cwd.clone(),
                    exports: "export FOO='baz'\n".into(),
                }),
            })
        }

        async fn output(&self, _tail: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
            Ok(CommandOutput::empty(OutputView::Snapshot))
        }

        async fn kill(&self) -> tools::BackendResult<()> {
            Ok(())
        }

        fn request_kill(&self) {}

        async fn release(&self) -> tools::BackendResult<()> {
            Ok(())
        }
    }

    struct RecordingBackend {
        captured_flags: Arc<Mutex<Vec<bool>>>,
        mutated_cwd: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl CommandBackend for RecordingBackend {
        fn accepts_shell_wrapper(&self) -> bool {
            false
        }

        async fn spawn(
            &self,
            spec: CommandSpec,
            _cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
            self.captured_flags
                .lock()
                .expect("captured flags")
                .push(spec.capture_shell_state);
            Ok(Arc::new(MockHandle {
                mutated_cwd: self.mutated_cwd.clone(),
            }))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mutated_dir = dir.path().join("mutated");
    std::fs::create_dir(&mutated_dir).unwrap();

    let state = Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf())));
    let tasks = Arc::new(TaskRegistry::new());
    let captured_flags = Arc::new(Mutex::new(Vec::new()));
    let tool = bash_tool(
        Arc::clone(&state),
        tasks,
        Arc::new(RecordingBackend {
            captured_flags: Arc::clone(&captured_flags),
            mutated_cwd: mutated_dir.clone(),
        }),
    );

    let ro_res = tool
        .run(
            &ctx(dir.path()).with_read_only_bash(true),
            BashArgs {
                command: "pwd".into(),
                description: None,
                timeout: Some(5_000),
                block_until_ms: None,
            },
        )
        .await;
    assert!(ro_res.ok, "{}", ro_res.prompt_text);
    assert_eq!(shell_snapshot(&state).cwd, dir.path());
    assert_eq!(shell_snapshot(&state).exports, "");

    let rw_res = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "pwd".into(),
                description: None,
                timeout: Some(5_000),
                block_until_ms: None,
            },
        )
        .await;
    assert!(rw_res.ok, "{}", rw_res.prompt_text);
    assert_eq!(shell_snapshot(&state).cwd, mutated_dir);
    assert_eq!(shell_snapshot(&state).exports, "export FOO='baz'\n");

    assert_eq!(*captured_flags.lock().unwrap(), vec![false, true]);
}

#[tokio::test]
async fn background_receipt_requires_durable_registration() {
    for fail in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let store =
            Arc::new(tools::TaskLogStore::new_persistent(&path, Default::default()).unwrap());
        let tasks = Arc::new(TaskRegistry::new().with_log_store(store.clone()));
        let tool = BashTool::new(
            Arc::new(BashRegistry::new()),
            Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
            tasks.clone(),
        );
        let meta = tools::tasks_meta_path_for(&path);
        if fail {
            std::fs::create_dir(&meta).unwrap();
        }
        let result = tool
            .run(
                &ctx(dir.path()),
                BashArgs {
                    command: "sleep 8".into(),
                    description: Some("durability probe".into()),
                    timeout: None,
                    block_until_ms: Some(0),
                },
            )
            .await;
        if fail {
            assert!(
                !result.ok
                    && result
                        .prompt_text
                        .contains("Failed to save background task"),
                "{result:?}"
            );
            assert!(!tasks.has_active_tasks());
        } else {
            // No yield or explicit sync before taking a crash snapshot.
            let saved = std::fs::read(&meta).unwrap();
            let id = tasks.running_snapshots()[0].id.clone();
            assert!(result.ok && result.prompt_text.contains(&id));
            tasks.kill_all().await;
            let copy = dir.path().join("crash.jsonl");
            let copy_meta = tools::tasks_meta_path_for(&copy);
            std::fs::create_dir(copy_meta.parent().unwrap()).unwrap();
            std::fs::write(copy_meta, saved).unwrap();
            let recovered = tools::TaskLogStore::recover_persisted_tasks(&copy).unwrap();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].id, id);
            assert!(recovered[0].needs_model_delivery);
            assert!(!recovered[0].detached);
            assert_eq!(recovered[0].origin, tools::TaskOrigin::Background);
        }
        store.quiesce_for_delete().await;
    }
}

#[tokio::test]
async fn native_drain_keeps_buffered_output_behind_slow_observer() {
    #[derive(Default)]
    struct Slow(Mutex<String>);
    #[async_trait::async_trait]
    impl tools::ToolOutputObserver for Slow {
        async fn send(&self, delta: tools::ToolOutputDelta) -> bool {
            if delta.text.contains("FIRST") {
                tokio::time::sleep(Duration::from_millis(2700)).await;
            }
            self.0.lock().unwrap().push_str(&delta.text);
            true
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let observer = Arc::new(Slow::default());
    let mut spec = required_spec(dir.path(), "printf 'FIRST\\n'; sleep 0.2; printf 'LAST\\n'");
    spec.sandbox = SandboxRequirement::NotRequired;
    spec.capture_shell_state = false;
    spec.output_observer = Some(observer.clone());
    let handle = NativeCommandBackend::new()
        .spawn(spec, CancellationToken::new())
        .await
        .unwrap();
    let exit = handle.wait().await.unwrap();
    assert_eq!(exit.code, Some(0));
    let output = handle.output(None).await.unwrap();
    assert_eq!(output.stdout, b"FIRST\nLAST\n");
    assert_eq!(observer.0.lock().unwrap().as_str(), "FIRST\nLAST\n");
    assert!(!output.truncated);
    handle.release().await.unwrap();
}

#[tokio::test]
async fn bg_contract_detach_matrix_external() {
    struct External;
    #[async_trait::async_trait]
    impl CommandBackend for External {
        async fn spawn(
            &self,
            spec: CommandSpec,
            cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
            NativeCommandBackend::new().spawn(spec, cancel).await
        }
    }
    super::bash::check_detach_matrix(Arc::new(External)).await;
}

#[tokio::test]
async fn bg_contract_detach_matrix_invalid_and_spawn_failure() {
    use serde_json::json;
    struct Reject(AtomicUsize);
    #[async_trait::async_trait]
    impl CommandBackend for Reject {
        async fn spawn(
            &self,
            _: CommandSpec,
            _: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(tools::BackendError::io("spawn failed"))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let tasks = Arc::new(TaskRegistry::new());
    let backend = Arc::new(Reject(AtomicUsize::new(0)));
    let mut tool = bash_tool(
        Arc::new(Mutex::new(ShellState::new(dir.path().into()))),
        tasks.clone(),
        backend.clone(),
    );
    let capacity = || (tasks.has_active_tasks(), tasks.undelivered_count());
    let capacity_before = capacity();
    assert!(serde_json::from_value::<BashArgs>(json!({"command":"true","detach":true})).is_err());
    let mut args: BashArgs = serde_json::from_value(json!({"command":"true"})).unwrap();
    args.block_until_ms = Some(0);
    tool.can_background_bash = false;
    assert!(!tool.run(&ctx(dir.path()), args.clone()).await.ok);
    let spawn_count_after_invalid = backend.0.load(std::sync::atomic::Ordering::SeqCst);
    let capacity_after_invalid = capacity();
    assert_eq!(spawn_count_after_invalid, 0);
    assert_eq!(capacity_after_invalid, capacity_before);
    tool.can_background_bash = true;
    for ms in [0, 10] {
        args.block_until_ms = Some(ms);
        assert!(!tool.run(&ctx(dir.path()), args.clone()).await.ok);
        assert_eq!(capacity(), capacity_before);
        assert!(tasks.known_ids().is_empty());
    }
    assert_eq!(backend.0.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[derive(Default)]
struct ClockBackend {
    spawns: AtomicUsize,
    timeouts: Mutex<Vec<Duration>>,
}

struct ClockHandle {
    exit_on_recheck: bool,
    exited: Notify,
    // Pending -> first due sample -> exit recheck -> remote output available.
    snapshot_recheck: Option<(bool, AtomicUsize)>,
    trusted_start: Option<tokio::time::Instant>,
    resume: Option<Box<dyn Fn() + Send + Sync>>,
    snapshot_start: Option<tokio::time::Instant>,
    end: tokio::time::Instant,
    killed: CancellationToken,
}

#[async_trait::async_trait]
impl CommandHandle for ClockHandle {
    fn started_at(&self) -> Option<tokio::time::Instant> {
        self.trusted_start
    }

    fn output_monitoring(&self) -> tools::OutputMonitoring {
        if self.snapshot_start.is_some() {
            tools::OutputMonitoring::Snapshot
        } else {
            tools::OutputMonitoring::Stream
        }
    }
    async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
        if let Some(resume) = &self.resume {
            std::future::poll_fn(|_| {
                resume();
                std::task::Poll::<()>::Pending
            })
            .await;
        }
        let code = tokio::select! {
            _ = std::future::poll_fn(|_| {
                if let Some((_, phase)) = &self.snapshot_recheck {
                    use std::sync::atomic::Ordering::SeqCst;
                    let _ = phase.compare_exchange(1, 2, SeqCst, SeqCst);
                }
                std::task::Poll::<()>::Pending
            }) => unreachable!(),
            _ = self.exited.notified() => 7,
            _ = tokio::time::sleep_until(self.end) => 0,
            _ = self.killed.cancelled() => 0,
        };
        Ok(tools::CommandExit {
            code: Some(code),
            signal: None,
            timed_out: false,
            cancelled: self.killed.is_cancelled(),
            shell: None,
        })
    }
    async fn output(&self, _: Option<OutputCursor>) -> tools::BackendResult<CommandOutput> {
        let mut out = CommandOutput::empty(OutputView::Snapshot);
        if let Some((slow, phase)) = &self.snapshot_recheck {
            use std::sync::atomic::Ordering::SeqCst;
            if self.snapshot_start.unwrap().elapsed() >= Duration::from_secs(120) {
                if phase.load(SeqCst) == 2 {
                    if self.exit_on_recheck {
                        // The exit poll has just returned Pending. Complete the
                        // process and return unchanged output in this same poll.
                        self.exited.notify_one();
                        return Ok(out);
                    }
                    if *slow && !self.killed.is_cancelled() {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    out.stdout = b"resumed".to_vec();
                    out.stdout_total = out.stdout.len();
                } else {
                    phase.store(1, SeqCst);
                }
            }
            return Ok(out);
        }
        out.truncated = self
            .snapshot_start
            .is_some_and(|start| (120..150).contains(&start.elapsed().as_secs()));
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
        Ok(())
    }
}

#[async_trait::async_trait]
impl CommandBackend for ClockBackend {
    fn accepts_shell_wrapper(&self) -> bool {
        false
    }
    async fn spawn(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
        self.spawns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.timeouts.lock().unwrap().push(spec.deadline);
        let seconds = match spec.command.as_str() {
            "short" => 1,
            "compile" => 165,
            "heartbeat" => 361,
            _ => 400,
        };
        let start = tokio::time::Instant::now();
        if spec.command == "trusted" {
            tokio::time::sleep(Duration::from_secs(10)).await;
            spec.raw_log_sink.as_ref().unwrap()(b"early");
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        if spec.command == "opaque" {
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        let resume = if spec.command == "resume" {
            let sink = spec.raw_log_sink.clone().unwrap();
            let polls = AtomicUsize::new(0);
            Some(Box::new(move || {
                // Inject a byte in the exit recheck following the stall candidate.
                if start.elapsed().as_secs() == 120
                    && polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
                {
                    sink(b"resumed");
                }
            }) as Box<dyn Fn() + Send + Sync>)
        } else {
            None
        };
        if matches!(spec.command.as_str(), "heartbeat" | "early") {
            let sink = spec.raw_log_sink.unwrap();
            tokio::spawn(async move {
                let (count, delay) = if seconds == 361 { (6, 60) } else { (1, 10) };
                for _ in 0..count {
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                    sink(b"same");
                }
            });
        }
        Ok(Arc::new(ClockHandle {
            exit_on_recheck: spec.command == "snapshot-exit",
            exited: Notify::new(),
            trusted_start: (spec.command == "trusted").then_some(start),
            resume,
            snapshot_start: spec.command.starts_with("snapshot").then_some(start),
            snapshot_recheck: spec
                .command
                .strip_prefix("snapshot-")
                .map(|case| (case == "slow", AtomicUsize::new(0))),
            end: tokio::time::Instant::now() + Duration::from_secs(seconds),
            killed: cancel,
        }))
    }
}

fn clock_tool() -> (BashTool, ToolContext, Arc<ClockBackend>) {
    let backend = Arc::new(ClockBackend::default());
    let cwd = std::env::temp_dir();
    (
        bash_tool(
            Arc::new(Mutex::new(ShellState::new(cwd.clone()))),
            Default::default(),
            backend.clone(),
        ),
        ctx(&cwd),
        backend,
    )
}

fn clock_args(command: &str) -> BashArgs {
    serde_json::from_value(serde_json::json!({"command":command})).unwrap()
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_external_default_and_compile() {
    for (cmd, first) in [("compile", 120), ("early", 130)] {
        let (tool, context, backend) = clock_tool();
        let start = tokio::time::Instant::now();
        let result = tool.run(&context, clock_args(cmd)).await;
        assert_eq!(start.elapsed().as_secs(), 30);
        assert_eq!(
            *backend.timeouts.lock().unwrap(),
            [Duration::from_secs(36_000)]
        );
        let ids = tool.tasks.known_ids();
        assert_eq!(ids.len(), 1);
        assert!(result.prompt_text.contains(&ids[0]));
        let wait = tool
            .tasks
            .wait_all_with_reason(&ids, 150000, &context.cancel)
            .await;
        assert_eq!(wait.items[0].reason, tools::WaitReason::SuspectedStall);
        assert_eq!(start.elapsed().as_secs(), first);
        let p = wait.items[0].progress.unwrap();
        assert_eq!(
            (p.elapsed_ms, p.idle_ms, p.output_bytes),
            (first * 1000, 120000, if first == 130 { 4 } else { 0 })
        );
        if cmd == "compile" {
            let next = tool
                .tasks
                .wait_all_with_reason(&ids, 60000, &context.cancel)
                .await;
            assert_eq!(next.items[0].reason, tools::WaitReason::Completed);
            assert_eq!(
                next.items[0].snapshot.as_ref().unwrap().status,
                TaskStatus::Exited(0)
            );
            assert_eq!(start.elapsed().as_secs(), 165);
        } else {
            let next = tool
                .tasks
                .wait_all_with_reason(&ids, 150000, &context.cancel)
                .await;
            assert_eq!(next.items[0].progress.unwrap().stall_count, 2);
            assert_eq!(start.elapsed().as_secs(), 250);
        }
        assert_eq!(backend.spawns.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_external_heartbeat_and_early_alert() {
    for (cmd, block, handoff) in [("heartbeat", 0, 0), ("quiet", 200000, 120)] {
        let (tool, context, _) = clock_tool();
        let mut args = clock_args(cmd);
        args.block_until_ms = Some(block);
        let start = tokio::time::Instant::now();
        let result = tool.run(&context, args).await;
        assert_eq!(start.elapsed().as_secs(), handoff);
        let ids = tool.tasks.known_ids();
        assert_eq!(ids.len(), 1);
        if block > 0 {
            assert!(result.prompt_text.contains("idle_ms: 120000"));
            let next = tool
                .tasks
                .wait_all_with_reason(&ids, 60000, &context.cancel)
                .await;
            assert_eq!(next.items[0].reason, tools::WaitReason::Deadline);
            assert_eq!(start.elapsed().as_secs(), 180);
        } else {
            let wait = tool
                .tasks
                .wait_all_with_reason(&ids, 370000, &context.cancel)
                .await;
            assert_eq!(wait.items[0].reason, tools::WaitReason::Completed);
            assert_eq!(start.elapsed().as_secs(), 361);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_external_deadlines() {
    for timeout in [10, 45] {
        let (tool, context, _) = clock_tool();
        let mut args = clock_args("quiet");
        args.timeout = Some(timeout * 1000);
        args.block_until_ms = Some(30001);
        let start = tokio::time::Instant::now();
        let result = tool.run(&context, args).await;
        if timeout == 10 {
            assert!(!result.ok && result.prompt_text.contains("timeout"));
            assert!(tool.tasks.known_ids().is_empty());
        } else {
            let ids = tool.tasks.known_ids();
            let done = tool.tasks.wait(&ids[0], 90000).await.unwrap();
            assert!(!done.status.is_running());
            assert_eq!(
                tool.tasks.record_snapshot(&ids[0]).unwrap().termination,
                Some(tools::TerminationReason::TimedOut)
            );
        }
        assert_eq!(start.elapsed().as_secs(), timeout);
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_capacity_default_before_spawn() {
    for (count, reason) in [
        (32, "Maximum active background tasks (32) reached"),
        (256, "Maximum undelivered background tasks (256) reached"),
    ] {
        let (mut tool, context, backend) = clock_tool();
        let tasks = tool.tasks.clone();
        let mut ids = Vec::new();
        for i in 0..count {
            let id = tasks.register_reserved(
                tasks.reserve_capacity().unwrap(),
                "fixture".into(),
                1,
                Default::default(),
                None,
            );
            if count == 256 && i != 255 {
                tasks.commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None);
            }
            ids.push(id);
        }
        let denied = tool.run(&context, clock_args("short")).await;
        assert_eq!(backend.spawns.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            !denied.ok && denied.prompt_text.contains(reason),
            "{}",
            denied.prompt_text
        );
        tool.can_background_bash = false;
        let mut explicit = clock_args("short");
        explicit.block_until_ms = Some(0);
        assert!(!tool.run(&context, explicit).await.ok);
        assert!(tool.run(&context, clock_args("short")).await.ok);
        assert_eq!(
            *backend.timeouts.lock().unwrap(),
            [Duration::from_secs(120)]
        );
        let id = ids.last().unwrap();
        assert_eq!(tasks.snapshot(id).unwrap().status, TaskStatus::Running);
        let signal = tasks.stop_notify(id).unwrap();
        let (stop, ()) = tokio::join!(tasks.kill(id), async {
            signal.notified().await;
            tasks.commit_terminal(
                id,
                tools::TerminationReason::ModelStopped,
                false,
                false,
                None,
            );
        });
        assert_eq!(stop, KillOutcome::Killed);
        if count == 256 {
            tasks.mark_delivered(id);
            tasks.release_undelivered_slot(id);
        }
        tool.can_background_bash = true;
        assert!(tool.run(&context, clock_args("short")).await.ok);
        assert_eq!(backend.spawns.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(tasks.reserve_capacity().is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_snapshot_truncation_at_handoff() {
    for block in [120000, 200000] {
        let (tool, context, _) = clock_tool();
        let mut args = clock_args("snapshot");
        args.block_until_ms = Some(block);
        let start = tokio::time::Instant::now();
        let result = tool.run(&context, args).await;
        assert_eq!(start.elapsed().as_millis(), block as u128);
        assert!(
            !result.prompt_text.contains("wait_reason: suspected_stall"),
            "{}",
            result.prompt_text
        );
        let wait = tool
            .tasks
            .wait_all_with_reason(&tool.tasks.known_ids(), 180000, &context.cancel)
            .await;
        assert_eq!(wait.items[0].reason, tools::WaitReason::SuspectedStall);
        assert_eq!(start.elapsed().as_secs(), 270);
        assert_eq!(wait.items[0].progress.unwrap().stall_count, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_opaque_rpc_charges_wait_but_not_silence() {
    let (tool, context, _) = clock_tool();
    let start = tokio::time::Instant::now();
    let result = tool.run(&context, clock_args("opaque")).await;
    assert!(result.ok);
    assert_eq!(start.elapsed().as_secs(), 30);
    let wait = tool
        .tasks
        .wait_all_with_reason(&tool.tasks.known_ids(), 150000, &context.cancel)
        .await;
    assert_eq!(wait.items[0].reason, tools::WaitReason::SuspectedStall);
    assert_eq!(start.elapsed().as_secs(), 140);
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_resumed_before_handoff_keeps_waiting() {
    let (tool, context, backend) = clock_tool();
    let mut args = clock_args("resume");
    args.block_until_ms = Some(200000);
    let start = tokio::time::Instant::now();
    let result = tool.run(&context, args).await;
    assert_eq!(start.elapsed().as_secs(), 200);
    assert!(!result.prompt_text.contains("wait_reason: suspected_stall"));
    let ids = tool.tasks.known_ids();
    assert_eq!(ids.len(), 1);
    assert_eq!(backend.spawns.load(std::sync::atomic::Ordering::SeqCst), 1);
    let wait = tool
        .tasks
        .wait_all_with_reason(&ids, 60000, &context.cancel)
        .await;
    let p = wait.items[0].progress.unwrap();
    assert_eq!(
        (p.output_bytes, p.stall_count, p.elapsed_ms),
        (7, 1, 240000)
    );
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_trusted_start_preserves_early_output_and_deadline() {
    let (tool, context, _) = clock_tool();
    let mut args = clock_args("trusted");
    args.timeout = Some(145000);
    let start = tokio::time::Instant::now();
    let result = tool.run(&context, args).await;
    assert!(result.ok);
    assert_eq!(start.elapsed().as_secs(), 30);
    let ids = tool.tasks.known_ids();
    let wait = tool
        .tasks
        .wait_all_with_reason(&ids, 150000, &context.cancel)
        .await;
    assert_eq!(wait.items[0].reason, tools::WaitReason::SuspectedStall);
    let p = wait.items[0].progress.unwrap();
    assert_eq!(
        (p.elapsed_ms, p.idle_ms, p.output_bytes),
        (130000, 120000, 5)
    );
    assert_eq!(start.elapsed().as_secs(), 130);
    tool.tasks.wait(&ids[0], 60000).await.unwrap();
    assert_eq!(start.elapsed().as_secs(), 145);
    assert_eq!(
        tool.tasks.record_snapshot(&ids[0]).unwrap().termination,
        Some(tools::TerminationReason::TimedOut)
    );
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_opaque_rpc_total_budget() {
    for block in [None, Some(0)] {
        let (tool, context, _) = clock_tool();
        let mut args = clock_args("opaque");
        args.block_until_ms = block;
        args.timeout = Some(45000);
        let start = tokio::time::Instant::now();
        let result = tool.run(&context, args).await;
        assert!(result.ok);
        let ids = tool.tasks.known_ids();
        tool.tasks.wait(&ids[0], 70000).await.unwrap();
        assert_eq!(start.elapsed().as_secs(), 45);
        assert_eq!(
            tool.tasks.record_snapshot(&ids[0]).unwrap().termination,
            Some(tools::TerminationReason::TimedOut)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_snapshot_resumes_during_exit_recheck() {
    let (tool, context, backend) = clock_tool();
    let mut args = clock_args("snapshot-resume");
    args.block_until_ms = Some(200000);
    let start = tokio::time::Instant::now();
    let result = tool.run(&context, args).await;
    assert_eq!(start.elapsed().as_secs(), 200);
    assert!(result.ok && !result.prompt_text.contains("wait_reason: suspected_stall"));
    assert_eq!(backend.spawns.load(std::sync::atomic::Ordering::SeqCst), 1);
    let ids = tool.tasks.known_ids();
    assert_eq!(ids.len(), 1);
    let wait = tool
        .tasks
        .wait_all_with_reason(&ids, 60000, &context.cancel)
        .await;
    assert_eq!(wait.items[0].reason, tools::WaitReason::SuspectedStall);
    let p = wait.items[0].progress.unwrap();
    assert_eq!(
        (p.output_bytes, p.stall_count, p.elapsed_ms),
        (7, 1, 240000)
    );
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_snapshot_recheck_respects_timeout_and_cancel() {
    for cancel in [false, true] {
        let (tool, context, _) = clock_tool();
        let mut args = clock_args("snapshot-slow");
        args.block_until_ms = Some(200000);
        args.timeout = Some(121000);
        let start = tokio::time::Instant::now();
        if cancel {
            let token = context.cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(120500)).await;
                token.cancel();
            });
        }
        let result = tool.run(&context, args).await;
        assert_eq!(
            start.elapsed().as_millis(),
            if cancel { 120500 } else { 121000 }
        );
        assert!(!result.ok, "{}", result.prompt_text);
        assert!(tool.tasks.known_ids().is_empty());
        assert!(!tool.tasks.has_active_tasks());
        if !cancel {
            assert!(result.prompt_text.contains("timeout"));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_snapshot_recheck_cannot_extend_foreground_limit() {
    let (tool, context, _) = clock_tool();
    let mut args = clock_args("snapshot-slow");
    args.block_until_ms = Some(120500);
    let start = tokio::time::Instant::now();
    let result = tool.run(&context, args).await;
    assert_eq!(start.elapsed().as_millis(), 120500);
    assert!(result.ok && !result.prompt_text.contains("wait_reason: suspected_stall"));
    assert_eq!(tool.tasks.known_ids().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn bg_p0_clock_final_snapshot_makes_exit_ready() {
    let (tool, context, _) = clock_tool();
    let mut args = clock_args("snapshot-exit");
    args.block_until_ms = Some(200000);
    let start = tokio::time::Instant::now();
    let result = tool.run(&context, args).await;
    assert_eq!(start.elapsed(), Duration::from_secs(120));
    assert!(
        !result.ok && result.prompt_text.contains("exit: 7"),
        "{}",
        result.prompt_text
    );
    assert!(!result.prompt_text.contains("suspected_stall"));
    assert!(!result.prompt_text.contains("task_id:"));
    assert!(tool.tasks.known_ids().is_empty());
    assert!(!tool.tasks.has_active_tasks());
    assert_eq!(tool.tasks.undelivered_count(), 0);
}
