use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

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
    BashTool {
        registry: Arc::new(BashRegistry::new()),
        state,
        tasks,
        backend,
    }
}

fn ctx(dir: &std::path::Path) -> ToolContext {
    ToolContext::new(dir.to_path_buf(), CancellationToken::new()).with_execution(owner())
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
                background: None,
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
                background: None,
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
                background: None,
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
    let immediate = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "cd / && export DEMO='background-must-not-stick'; sleep 30".into(),
                timeout: None,
                description: None,
                background: Some(true),
                block_until_ms: None,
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
    let killed = kill_tool
        .run(
            &ctx(dir.path()),
            KillTaskArgs {
                task_id: immediate_id.clone(),
            },
        )
        .await;
    assert!(killed.ok, "{}", killed.prompt_text);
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
                background: None,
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
                    background: Some(true),
                    block_until_ms: None,
                },
            )
            .await;
        assert!(finished.ok, "{}", finished.prompt_text);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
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
    handle.release().await.expect("release");
}

fn running_task(command: &str, handle: Arc<dyn CommandHandle>) -> BackgroundTask {
    BackgroundTask {
        command: command.to_string(),
        handle,
        output: Arc::new(Mutex::new(String::new())),
        status: Arc::new(Mutex::new(TaskStatus::Running)),
        notify: Arc::new(Notify::new()),
        waiter: Mutex::new(None),
        pump: Mutex::new(None),
        completed_seq: Arc::new(AtomicU64::new(0)),
        active_waiters: Arc::new(AtomicUsize::new(0)),
    }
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
