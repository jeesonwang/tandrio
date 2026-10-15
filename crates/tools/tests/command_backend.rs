use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use tools::implementations::bash::{BashArgs, BashTool};
use tools::implementations::kill_task::{KillTaskArgs, KillTaskTool};
use tools::implementations::task_output::{TaskOutputArgs, TaskOutputTool};
use tools::{
    command_model_text, BashRegistry, ClientCommandBackend, CommandBackend, CommandSpec,
    ExecutionOwner, HelperCommandBackend, KillOutcome, NativeCommandBackend, OutputCursor,
    OutputView, OwnedStateDump, SandboxRequirement, ShellState, ShellStateSnapshot, TaskRegistry,
    Tool, ToolContext,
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
