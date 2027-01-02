use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use tools::implementations::bash::{
    clamp_timeout, BashArgs, BashTool, DEFAULT_BACKGROUND_MAX_RUNTIME,
};
use tools::{
    BashRegistry, NativeCommandBackend, ShellDispatchCheck, TaskRegistry, Tool, ToolBridge,
    ToolContext, ToolDisplayData, ToolDisplayStatus, ToolRunResult,
};

fn ctx(cwd: &Path) -> ToolContext {
    ToolContext::new(cwd.to_path_buf(), CancellationToken::new())
}

fn fg_tool() -> BashTool {
    let cwd = std::env::temp_dir();
    BashTool {
        registry: Arc::new(BashRegistry::new()),
        state: Arc::new(std::sync::Mutex::new(tools::ShellState::new(cwd))),
        tasks: Arc::new(TaskRegistry::new()),
        backend: Arc::new(NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    }
}

fn live_bridge(_cwd: &Path) -> ToolBridge {
    ToolBridge::mvp()
}

fn task_id(text: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix("task_id: "))
        .unwrap()
        .trim()
        .to_string()
}

async fn run_on(command: &str, extra: serde_json::Value) -> ToolRunResult {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let mut args = extra;
    args.as_object_mut()
        .unwrap()
        .insert("command".into(), serde_json::json!(command));
    let out = bridge.call(ctx(dir.path()), "bash", args, "c-run-on").await;
    bridge.kill_all_background().await;
    out
}

async fn run(command: &str, timeout: Option<u64>) -> ToolRunResult {
    let cwd = std::env::temp_dir();
    let tool = BashTool {
        registry: Arc::new(BashRegistry::new()),
        state: Arc::new(std::sync::Mutex::new(tools::ShellState::new(cwd.clone()))),
        tasks: Arc::new(TaskRegistry::new()),
        backend: Arc::new(NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    };
    tool.run(
        &ctx(&cwd),
        BashArgs {
            command: command.to_string(),
            timeout,
            description: None,
            block_until_ms: None,
        },
    )
    .await
}

#[tokio::test]
async fn nonzero_exit_is_ok_false_but_captures_output() {
    let out = run("echo hi; exit 3", None).await;
    assert!(!out.ok);
    assert!(out.prompt_text.contains("hi"));
    assert!(out.prompt_text.contains('3'));
}

#[tokio::test]
async fn timeout_kills_process() {
    let start = Instant::now();
    let out = run("sleep 30", Some(200)).await;
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(!out.ok);
    assert!(out.prompt_text.to_lowercase().contains("timeout"));
}

#[tokio::test]
async fn cancel_kills_process_group() {
    let mut bridge = ToolBridge::new();
    let registry = Arc::clone(&bridge.bash);
    let state = bridge.shell_state();
    let tasks = Arc::clone(&bridge.tasks);
    bridge.register(BashTool {
        registry,
        state,
        tasks,
        backend: Arc::new(NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    });
    let bridge = Arc::new(bridge);

    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(std::env::temp_dir(), cancel.clone());

    let start = Instant::now();
    let running = {
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move {
            bridge
                .call(
                    ctx,
                    "bash",
                    serde_json::json!({"command": "sleep 60"}),
                    "c-cancel",
                )
                .await
        })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    bridge.kill_foreground_bash();

    let out = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("bash did not return within 2s")
        .expect("bash task join");
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(!out.ok);
}

#[tokio::test]
async fn already_cancelled_background_command_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().to_path_buf(),
        ))),
        Arc::new(TaskRegistry::new()),
    );
    let context = ctx(dir.path());
    context.cancel.cancel();

    let result = tool
        .run(
            &context,
            BashArgs {
                command: "printf launched > marker.txt".into(),
                timeout: Some(2000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    let tasks = tool.tasks.snapshots();
    tool.tasks.kill_all().await;

    assert_eq!(result.outcome, protocol::InvocationOutcome::Cancelled);
    assert!(tasks.is_empty(), "cancelled command registered a task");
    assert!(!dir.path().join("marker.txt").exists());
}

#[tokio::test]
async fn truncates_large_output_head_and_tail() {
    let out = run("python3 -c 'print(\"x\"*80000)'", None).await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("truncated"));
    assert!(out.prompt_text.len() < 40_000);
}

#[tokio::test]
async fn drains_stdout_and_stderr_concurrently_without_pipe_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(
            dir.path().join("drain.jsonl"),
            tools::TaskLogConfig::default(),
        )
        .unwrap(),
    );
    let tool = fg_tool();
    tool.tasks.set_log_store(Arc::clone(&store));
    let command = r#"
( printf 'STDOUT_HEAD'; dd if=/dev/zero bs=1024 count=256 2>/dev/null | tr '\0' 'x'; printf 'STDOUT_TAIL' ) &
( printf 'STDERR_HEAD'; dd if=/dev/zero bs=1024 count=256 2>/dev/null | tr '\0' 'y'; printf 'STDERR_TAIL' ) >&2 &
wait
"#;
    let start = Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(3),
        tool.run(
            &ctx(dir.path()),
            BashArgs {
                command: command.into(),
                timeout: Some(10_000),
                description: None,
                block_until_ms: None,
            },
        ),
    )
    .await
    .expect("stdout/stderr drain deadlocked");
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(out.ok, "{}", out.prompt_text);
    assert!(
        out.prompt_text.len() <= tools::MAX_DISPLAY_BYTES,
        "len={}",
        out.prompt_text.len()
    );
    assert!(out.prompt_text.contains("truncated"), "{}", out.prompt_text);
    let marker = "Full output: ";
    let start_idx = out
        .prompt_text
        .find(marker)
        .expect("Full output path must appear")
        + marker.len();
    let path_str = out.prompt_text[start_idx..]
        .split(". Use read_file")
        .next()
        .unwrap()
        .trim();
    let disk_content = std::fs::read_to_string(path_str).expect("read foreground log");
    assert!(disk_content.contains("STDOUT_HEAD"));
    assert!(disk_content.contains("STDOUT_TAIL"));
    assert!(disk_content.contains("STDERR_HEAD"));
    assert!(disk_content.contains("STDERR_TAIL"));
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn timeout_is_milliseconds_not_seconds() {
    let start = Instant::now();
    let out = run("sleep 2", Some(50)).await;
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(!out.ok);
}

#[test]
fn default_and_cap() {
    assert_eq!(clamp_timeout(None), 120_000);
    assert_eq!(clamp_timeout(Some(0)), 120_000);
    assert_eq!(clamp_timeout(Some(1_000)), 1_000);
    assert_eq!(clamp_timeout(Some(1_000_000)), 300_000);
}

#[test]
fn args_accept_string_timeout() {
    let args: BashArgs = serde_json::from_value(serde_json::json!({
        "command": "true",
        "timeout": "120000"
    }))
    .unwrap();
    assert_eq!(args.timeout, Some(120_000));
}

#[tokio::test]
async fn second_call_sees_cd_and_exported_var() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let registry = Arc::new(BashRegistry::new());
    let state = Arc::new(std::sync::Mutex::new(tools::ShellState::new(
        dir.path().to_path_buf(),
    )));
    let tool = BashTool {
        registry,
        state: state.clone(),
        tasks: Arc::new(TaskRegistry::new()),
        backend: Arc::new(NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    };
    let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
    let first = tool
        .run(
            &ctx,
            BashArgs {
                command: format!("cd '{}' && export FOO=bar", nested.display()),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(first.ok, "{}", first.prompt_text);
    let second = tool
        .run(
            &ctx,
            BashArgs {
                command: "pwd; printf '%s' \"$FOO\"".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(second.ok, "{}", second.prompt_text);
    assert!(
        second.prompt_text.contains("nested"),
        "{}",
        second.prompt_text
    );
    assert!(second.prompt_text.contains("bar"), "{}", second.prompt_text);
}

#[test]
fn apply_dump_drops_internal_tandrio_vars() {
    let mut state = tools::ShellState::new(std::env::temp_dir());
    let dump = format!(
        "{}\0FOO=ok\nnext\0TANDRIO_SHELL_STATE=line1\nline2\0SHLVL=2\0",
        std::env::temp_dir().display()
    );
    assert!(state.apply_dump(dump.as_bytes()));
    assert!(state.exports.contains("FOO="));
    assert!(state.exports.contains("ok\nnext"));
    assert!(!state.exports.contains("TANDRIO_SHELL_STATE"));
    assert!(!state.exports.contains("line2"));
    assert!(!state.exports.contains("SHLVL="));
}

#[tokio::test]
async fn multiline_internal_export_does_not_corrupt_next_call() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = ToolBridge::mvp();
    let first = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "export TANDRIO_MULTILINE='line1\nline2'; export KEEP='ok\nnext'"
            }),
            "c-multiline-env",
        )
        .await;
    assert!(first.ok, "{}", first.prompt_text);
    let second = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command": "printf '%s' \"$KEEP\""}),
            "c-multiline-env-next",
        )
        .await;
    assert!(second.ok, "{}", second.prompt_text);
    assert!(
        second.prompt_text.contains("ok\nnext"),
        "{}",
        second.prompt_text
    );
}

#[cfg(unix)]
#[test]
fn private_state_file_is_mode_0600_and_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;

    let file = tools::private_state_file().unwrap();
    let path = file.path().to_path_buf();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(file);
    assert!(!path.exists());
}

#[tokio::test]
async fn background_returns_task_id_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = ToolBridge::mvp(); // BashTool 用 ctx.cwd 初始化空 ShellState
    let start = Instant::now();
    let out = bridge
        .call(
            ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
            "bash",
            serde_json::json!({"command": "sleep 30", "block_until_ms": 0}),
            "c-bg",
        )
        .await;
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("task_id:"), "{}", out.prompt_text);
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn background_bash_finished_display_includes_task_id() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = ToolBridge::mvp();
    let out = bridge
        .call(
            ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
            "bash",
            serde_json::json!({"command": "sleep 30", "block_until_ms": 0}),
            "call-bg",
        )
        .await;
    let ToolDisplayData::Execute(display) = out.display.expect("execute display") else {
        panic!("expected execute display");
    };
    let id = task_id(&out.prompt_text);
    assert_eq!(display.command, "sleep 30");
    assert_eq!(display.task_id.as_deref(), Some(id.as_str()));
    assert!(out.prompt_text.contains("task_id:"));
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn block_until_then_background() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let out = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "sleep 30",
                "block_until_ms": 200
            }),
            "c-block",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("task_id:"));
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn bg_p1_extreme_block_wait_cannot_extend_native_timeout() {
    let out = run_on(
        "exec sleep 30",
        serde_json::json!({"timeout": 200, "block_until_ms": i64::MAX}),
    )
    .await;
    assert!(
        !out.ok && out.prompt_text.contains("timeout after 200ms"),
        "{out:?}"
    );
    assert!(!out.prompt_text.contains("task_id:"));
}

#[tokio::test]
async fn timeout_shorter_than_block_until_kills() {
    let out = run_on(
        "sleep 30",
        serde_json::json!({"timeout": 200, "block_until_ms": 5000}),
    )
    .await;
    assert!(!out.ok);
    assert!(out.prompt_text.to_lowercase().contains("timeout"));
    assert!(!out.prompt_text.contains("task_id:"));
}

#[tokio::test]
async fn block_until_timeout_during_sigterm_grace_is_not_background() {
    // 100ms timeout starts ~200ms SIGTERM grace, which still covers block_until 150ms.
    let out = run_on(
        "trap '' TERM; while true; do sleep 30; done",
        serde_json::json!({"timeout": 100, "block_until_ms": 150}),
    )
    .await;
    assert!(
        !out.prompt_text.contains("task_id:"),
        "timeout during SIGTERM grace returned a background task id: {}",
        out.prompt_text
    );
    assert!(!out.ok, "{}", out.prompt_text);
    assert!(
        out.prompt_text.to_lowercase().contains("timeout"),
        "{}",
        out.prompt_text
    );
}

#[tokio::test]
async fn get_task_output_snapshot_and_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command":"sleep 30","block_until_ms":0}),
            "c",
        )
        .await;
    let id = started
        .prompt_text
        .lines()
        .find_map(|l| l.strip_prefix("task_id: "))
        .unwrap()
        .trim()
        .to_string();
    let snap = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id": id, "timeout": 0}),
            "w",
        )
        .await;
    assert!(snap.ok);
    assert!(snap.prompt_text.contains("running"));
    let missing = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id":"b-nope"}),
            "w2",
        )
        .await;
    assert!(!missing.ok);
    assert!(
        missing.prompt_text.contains("not found"),
        "{}",
        missing.prompt_text
    );
    assert!(
        missing.prompt_text.contains("b-nope"),
        "{}",
        missing.prompt_text
    );
    assert!(
        missing.prompt_text.contains(&id),
        "should list known task id {id}: {}",
        missing.prompt_text
    );
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn get_task_output_sees_output_while_background_task_still_running() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "printf 'hello-from-bg\\n'; sleep 30",
                "block_until_ms": 0
            }),
            "c-live",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let deadline = Instant::now() + Duration::from_secs(2);
    let snap = loop {
        let snap = bridge
            .call(
                ctx(dir.path()),
                "get_task_output",
                serde_json::json!({"task_id": id, "timeout": 0}),
                "w-live",
            )
            .await;
        if snap.prompt_text.contains("hello-from-bg") {
            break snap;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for background output: {}",
            snap.prompt_text
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(snap.ok, "{}", snap.prompt_text);
    assert!(snap.prompt_text.contains("running"), "{}", snap.prompt_text);
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn explicit_timeout_still_kills_immediate_background_task() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command":"sleep 30","block_until_ms":0,"timeout":200}),
            "c-timeout",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let done = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id":id,"timeout":2_000}),
            "w-timeout",
        )
        .await;
    assert!(done.prompt_text.contains("killed") || done.prompt_text.contains("signal"));
}

#[tokio::test]
async fn block_until_background_keeps_original_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command":"sleep 30","timeout":500,"block_until_ms":100}),
            "c-block-deadline",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let done = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id":id,"timeout":2_000}),
            "w-block-deadline",
        )
        .await;
    assert!(done.prompt_text.contains("killed") || done.prompt_text.contains("signal"));
}

#[tokio::test]
async fn bash_emits_output_deltas() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let tool = fg_tool();
    let ctx =
        ToolContext::new(std::env::temp_dir(), CancellationToken::new()).with_output(Some(tx));
    let out = tool
        .run(
            &ctx,
            BashArgs {
                command: "printf 'hello\\nworld\\n'".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(out.ok);
    let mut acc = String::new();
    while let Ok(delta) = rx.try_recv() {
        acc.push_str(&delta.text);
    }
    assert!(acc.contains("hello"), "{acc}");
}

#[tokio::test]
async fn bash_flushes_pending_bytes_at_eof() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let tool = fg_tool();
    let ctx =
        ToolContext::new(std::env::temp_dir(), CancellationToken::new()).with_output(Some(tx));
    let out = tool
        .run(
            &ctx,
            BashArgs {
                command: "printf 'no-newline'".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    let mut acc = String::new();
    while let Ok(delta) = rx.try_recv() {
        acc.push_str(&delta.text);
    }
    assert!(acc.contains("no-newline"), "{acc}");
}

#[tokio::test]
async fn bash_emits_when_pending_reaches_512_bytes() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let tool = fg_tool();
    let ctx =
        ToolContext::new(std::env::temp_dir(), CancellationToken::new()).with_output(Some(tx));
    let out = tool
        .run(
            &ctx,
            BashArgs {
                command: "python3 -c 'import sys; sys.stdout.write(\"a\"*600); sys.stdout.flush(); import time; time.sleep(0.2)'".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    let mut chunks = Vec::new();
    while let Ok(delta) = rx.try_recv() {
        chunks.push(delta.text);
    }
    assert!(
        chunks.iter().any(|c| c.len() >= 512),
        "expected a 512-byte emit, got {chunks:?}"
    );
}

#[tokio::test]
async fn bash_streaming_preserves_utf8_across_512_byte_boundary() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let tool = fg_tool();
    let ctx =
        ToolContext::new(std::env::temp_dir(), CancellationToken::new()).with_output(Some(tx));
    let out = tool
        .run(
            &ctx,
            BashArgs {
                command: "python3 -c 'import sys; sys.stdout.write(\"a\"*511+\"中\")'".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    let mut streamed = String::new();
    while let Ok(delta) = rx.try_recv() {
        streamed.push_str(&delta.text);
    }
    assert!(streamed.ends_with('中'), "{streamed:?}");
    assert!(!streamed.contains('\u{fffd}'), "{streamed:?}");
}

#[tokio::test]
async fn bash_streaming_drops_chunks_instead_of_growing_a_slow_queue() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let tool = fg_tool();
    let ctx =
        ToolContext::new(std::env::temp_dir(), CancellationToken::new()).with_output(Some(tx));
    let out = tool
        .run(
            &ctx,
            BashArgs {
                command: "python3 -c 'print(\"x\\n\"*10000, end=\"\")'".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(rx.try_recv().is_ok());
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn background_bash_keeps_emitting_after_returning_task_id() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let bridge = live_bridge(dir.path());
    let out = bridge
        .call(
            ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
                .with_output(Some(tx)),
            "bash",
            serde_json::json!({
                "command": "printf 'first\\n'; sleep 0.4; printf 'second\\n'",
                "block_until_ms": 0
            }),
            "c-stream-bg",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("task_id:"), "{}", out.prompt_text);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut acc = String::new();
    while Instant::now() < deadline {
        while let Ok(delta) = rx.try_recv() {
            acc.push_str(&delta.text);
        }
        if acc.contains("second") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(acc.contains("first"), "{acc}");
    assert!(acc.contains("second"), "{acc}");
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn get_task_output_does_not_replay_already_streamed_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
                .with_output(Some(tx)),
            "bash",
            serde_json::json!({
                "command": "printf 'hello-streamed\\n'; sleep 30",
                "block_until_ms": 0
            }),
            "c-no-replay",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut acc = String::new();
    while Instant::now() < deadline {
        while let Ok(delta) = rx.try_recv() {
            acc.push_str(&delta.text);
        }
        if acc.contains("hello-streamed") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(acc.contains("hello-streamed"), "{acc}");
    while rx.try_recv().is_ok() {}

    let (await_tx, mut await_rx) = tokio::sync::mpsc::channel(64);
    let snap = bridge
        .call(
            ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
                .with_output(Some(await_tx)),
            "get_task_output",
            serde_json::json!({"task_id": id, "timeout": 0}),
            "w-no-replay",
        )
        .await;
    assert!(snap.ok, "{}", snap.prompt_text);
    let mut replayed = String::new();
    while let Ok(delta) = await_rx.try_recv() {
        replayed.push_str(&delta.text);
    }
    assert!(
        !replayed.contains("hello-streamed"),
        "get_task_output must not replay streamed chunks: {replayed}"
    );
    bridge.kill_all_background().await;
}

fn owned_bridge(cwd: &Path) -> (ToolBridge, ToolContext) {
    let bridge = live_bridge(cwd);
    let mut context = ctx(cwd);
    context.execution_owner.session_id = "test-owner".into();
    bridge.bind_owner_session_id(context.execution_owner.session_id.clone());
    (bridge, context)
}

// These tests bypass the shell dispatcher. Mirror its separate request and
// call boundaries so the first progress snapshot precedes tool execution.
pub(super) async fn fresh_stop(
    mut context: ToolContext,
    tasks: &TaskRegistry,
    id: &str,
) -> ToolContext {
    let owner = &context.execution_owner.session_id;
    assert!(!owner.is_empty());
    assert_eq!(tasks.owner_session_id().as_ref(), Some(owner));
    if let Some(record) = tasks.record_snapshot(id) {
        assert_eq!(record.owner_session_id.as_ref(), Some(owner));
    }
    assert!(context.sampling_request_id.is_none() && context.stall_view.is_empty());
    let request = uuid::Uuid::now_v7().to_string();
    tasks.bind_stop_request(&request, &context.stall_view);
    tasks.prepare_stop_call(&request, id).await;
    context.sampling_request_id = Some(request);
    context
}

#[tokio::test]
async fn kill_task_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, context) = owned_bridge(dir.path());
    let out = bridge
        .call(
            fresh_stop(context, &bridge.tasks, "b-nope").await,
            "kill_task",
            serde_json::json!({"task_id": "b-nope"}),
            "k-nope",
        )
        .await;
    assert!(!out.ok);
    assert!(out.prompt_text.contains("not found"), "{}", out.prompt_text);
    assert!(out.prompt_text.contains("b-nope"), "{}", out.prompt_text);
    assert!(
        out.prompt_text.contains("No background tasks exist"),
        "{}",
        out.prompt_text
    );
}

#[cfg(unix)]
#[tokio::test]
async fn kill_task_terminates_running_background_process() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, context) = owned_bridge(dir.path());
    let started = bridge
        .call(
            context.clone(),
            "bash",
            serde_json::json!({
                "command": "printf '%s\\n' \"$$\" > bg.pid; sleep 30",
                "block_until_ms": 0
            }),
            "c-kill",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let pid_path = dir.path().join("bg.pid");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !pid_path.exists() {
        assert!(Instant::now() < deadline, "pid file");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pid: i32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);

    let killed = bridge
        .call(
            fresh_stop(context.clone(), &bridge.tasks, &id).await,
            "kill_task",
            serde_json::json!({"task_id": id}),
            "k",
        )
        .await;
    assert!(killed.ok, "{}", killed.prompt_text);
    assert!(
        killed.prompt_text.contains("killed"),
        "{}",
        killed.prompt_text
    );

    let rc = unsafe { libc::kill(pid, 0) };
    assert_eq!(rc, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );

    let snap = bridge
        .call(
            context,
            "get_task_output",
            serde_json::json!({"task_id": id, "timeout": 0}),
            "w",
        )
        .await;
    assert!(snap.ok, "{}", snap.prompt_text);
    assert!(
        snap.prompt_text.contains("killed") || snap.prompt_text.contains("signal"),
        "{}",
        snap.prompt_text
    );
}

#[tokio::test]
async fn kill_task_already_exited() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, context) = owned_bridge(dir.path());
    let started = bridge
        .call(
            context.clone(),
            "bash",
            serde_json::json!({"command": "true", "block_until_ms": 0}),
            "c-done",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let done = bridge
        .call(
            context.clone(),
            "get_task_output",
            serde_json::json!({"task_id": id, "timeout": 2_000}),
            "w-done",
        )
        .await;
    assert!(done.prompt_text.contains("exit: 0"), "{}", done.prompt_text);

    let out = bridge
        .call(
            fresh_stop(context, &bridge.tasks, &id).await,
            "kill_task",
            serde_json::json!({"task_id": id}),
            "k-done",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(
        out.prompt_text.contains("already_exited"),
        "{}",
        out.prompt_text
    );
}

#[cfg(unix)]
#[tokio::test]
async fn kill_task_leaves_other_background_tasks_running() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, context) = owned_bridge(dir.path());
    let first = bridge
        .call(
            context.clone(),
            "bash",
            serde_json::json!({
                "command": "printf '%s\\n' \"$$\" > first.pid; sleep 30",
                "block_until_ms": 0
            }),
            "c-first",
        )
        .await;
    let second = bridge
        .call(
            context.clone(),
            "bash",
            serde_json::json!({
                "command": "printf '%s\\n' \"$$\" > second.pid; sleep 30",
                "block_until_ms": 0
            }),
            "c-second",
        )
        .await;
    let first_id = task_id(&first.prompt_text);
    let second_id = task_id(&second.prompt_text);
    let first_pid_path = dir.path().join("first.pid");
    let second_pid_path = dir.path().join("second.pid");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !first_pid_path.exists() || !second_pid_path.exists() {
        assert!(Instant::now() < deadline, "pid files");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second_pid: i32 = std::fs::read_to_string(&second_pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let killed = bridge
        .call(
            fresh_stop(context.clone(), &bridge.tasks, &first_id).await,
            "kill_task",
            serde_json::json!({"task_id": first_id}),
            "k-first",
        )
        .await;
    assert!(killed.ok, "{}", killed.prompt_text);

    assert_eq!(unsafe { libc::kill(second_pid, 0) }, 0);
    let snap = bridge
        .call(
            context,
            "get_task_output",
            serde_json::json!({"task_id": second_id, "timeout": 0}),
            "w-second",
        )
        .await;
    assert!(snap.prompt_text.contains("running"), "{}", snap.prompt_text);
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn kill_task_unblocks_waiting_get_task_output() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, context) = owned_bridge(dir.path());
    let bridge = Arc::new(bridge);
    let started = bridge
        .call(
            context.clone(),
            "bash",
            serde_json::json!({"command": "sleep 30", "block_until_ms": 0}),
            "c-wait",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let waiting = {
        let bridge = std::sync::Arc::clone(&bridge);
        let context = context.clone();
        let id = id.clone();
        tokio::spawn(async move {
            bridge
                .call(
                    context,
                    "get_task_output",
                    serde_json::json!({"task_id": id, "timeout": 30_000}),
                    "w-block",
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let start = Instant::now();
    let killed = bridge
        .call(
            fresh_stop(context, &bridge.tasks, &id).await,
            "kill_task",
            serde_json::json!({"task_id": id}),
            "k-wait",
        )
        .await;
    assert!(killed.ok, "{}", killed.prompt_text);
    let snap = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("get_task_output should unblock after kill")
        .expect("join");
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(snap.ok, "{}", snap.prompt_text);
    assert!(
        snap.prompt_text.contains("killed") || snap.prompt_text.contains("signal"),
        "{}",
        snap.prompt_text
    );
}

#[cfg(unix)]
#[tokio::test]
async fn kill_task_wait_unblocks_only_after_sigkill_when_term_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, context) = owned_bridge(dir.path());
    let bridge = Arc::new(bridge);
    let started = bridge
        .call(
            context.clone(),
            "bash",
            serde_json::json!({
                "command": "trap '' TERM; printf '%s\\n' \"$$\" > bg.pid; while true; do sleep 1; done",
                "block_until_ms": 0
            }),
            "c-trap",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let pid_path = dir.path().join("bg.pid");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !pid_path.exists() {
        assert!(Instant::now() < deadline, "pid file");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pid: i32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);

    let waiting = {
        let bridge = std::sync::Arc::clone(&bridge);
        let context = context.clone();
        let id = id.clone();
        tokio::spawn(async move {
            bridge
                .call(
                    context,
                    "get_task_output",
                    serde_json::json!({"task_id": id, "timeout": 30_000}),
                    "w-trap",
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let start = Instant::now();
    let kill = {
        let bridge = std::sync::Arc::clone(&bridge);
        let id = id.clone();
        tokio::spawn(async move {
            bridge
                .call(
                    fresh_stop(context, &bridge.tasks, &id).await,
                    "kill_task",
                    serde_json::json!({"task_id": id}),
                    "k-trap",
                )
                .await
        })
    };
    let snap = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("get_task_output should unblock after kill")
        .expect("join");
    assert!(
        start.elapsed() >= Duration::from_millis(150),
        "wait must stay blocked through SIGTERM grace, elapsed {:?}",
        start.elapsed()
    );
    let killed = kill.await.expect("kill join");
    assert!(killed.ok, "{}", killed.prompt_text);
    assert!(snap.ok, "{}", snap.prompt_text);
    assert!(
        snap.prompt_text.contains("killed") || snap.prompt_text.contains("signal"),
        "{}",
        snap.prompt_text
    );
    let rc = unsafe { libc::kill(pid, 0) };
    assert_eq!(rc, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[tokio::test]
async fn get_task_output_accepts_parameter_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command": "sleep 30", "block_until_ms": 0}),
            "c-alias",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let snap = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_ids": [id], "timeout_ms": 0}),
            "w-alias",
        )
        .await;
    assert!(snap.ok, "{}", snap.prompt_text);
    assert!(snap.prompt_text.contains("running"), "{}", snap.prompt_text);
    let start = Instant::now();
    let waited = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_ids": [id], "timeout_ms": 250}),
            "w-alias-wait",
        )
        .await;
    assert!(waited.ok, "{}", waited.prompt_text);
    assert!(
        waited.prompt_text.contains("running"),
        "{}",
        waited.prompt_text
    );
    assert!(
        start.elapsed() >= Duration::from_millis(200),
        "timeout_ms alias must wait, elapsed {:?}",
        start.elapsed()
    );
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn get_task_output_wait_all_multiple_task_ids() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let first = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "printf one",
                "block_until_ms": 0
            }),
            "w-multi-a",
        )
        .await;
    let second = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "printf two",
                "block_until_ms": 0
            }),
            "w-multi-b",
        )
        .await;
    assert!(first.ok, "{}", first.prompt_text);
    assert!(second.ok, "{}", second.prompt_text);
    let id_a = first
        .prompt_text
        .lines()
        .find_map(|l| l.strip_prefix("task_id: "))
        .expect("first task id")
        .trim()
        .to_string();
    let id_b = second
        .prompt_text
        .lines()
        .find_map(|l| l.strip_prefix("task_id: "))
        .expect("second task id")
        .trim()
        .to_string();
    let out = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_ids": [id_a, id_b], "timeout_ms": 5000}),
            "w-multi",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(
        out.prompt_text.contains("wait_all") || out.summary.contains("wait_all"),
        "{}",
        out.prompt_text
    );
    let polled = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_ids": [id_a, id_b], "timeout": 0}),
            "w-multi-poll",
        )
        .await;
    assert!(polled.ok, "{}", polled.prompt_text);
    assert!(
        polled.prompt_text.contains("poll") || polled.summary.contains("poll"),
        "{}",
        polled.prompt_text
    );
    bridge.kill_all_background().await;
}

#[test]
fn background_task_tools_distinguish_bash_tasks_from_subagents() {
    let bridge = live_bridge(std::path::Path::new("."));
    let definitions = bridge.tool_definitions();
    let output = definitions
        .iter()
        .find(|spec| spec.name == "get_task_output")
        .unwrap();
    let kill = definitions
        .iter()
        .find(|spec| spec.name == "kill_task")
        .unwrap();
    let bash = definitions.iter().find(|spec| spec.name == "bash").unwrap();
    let props = bash.parameters["properties"].as_object().unwrap();
    assert_eq!(props.len(), 4);
    for key in ["command", "description", "block_until_ms", "timeout"] {
        assert!(props.contains_key(key));
    }
    let timeout = props["timeout"]["description"].as_str().unwrap();
    assert!(timeout.contains("300000 ms") && timeout.contains("host limit"));
    assert_eq!(kill.parameters["properties"].as_object().unwrap().len(), 1);
    assert!(kill.parameters["properties"]["task_id"].is_object());
    assert!(output.description.contains("background bash tasks"));
    assert!(output
        .description
        .contains("all of those bash tasks complete"));
    assert!(output.description.contains("does not wait on subagents"));
    assert!(output.description.contains("at most 20 ids"));
    assert!(output.description.contains("300000"));
    assert!(!kill.description.to_lowercase().contains("subagent"));
}

mod task_display {
    use super::*;

    fn display_task_id(started: &ToolRunResult) -> String {
        if let Some(ToolDisplayData::Execute(display)) = &started.display {
            if let Some(id) = &display.task_id {
                return id.clone();
            }
        }
        task_id(&started.prompt_text)
    }

    async fn kill_display_status(id: &str) -> ToolDisplayStatus {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, context) = owned_bridge(dir.path());
        let out = bridge
            .call(
                fresh_stop(context, &bridge.tasks, id).await,
                "kill_task",
                serde_json::json!({"task_id": id}),
                "k-task-display",
            )
            .await;
        match out.display {
            Some(ToolDisplayData::Task(display)) => {
                display.tasks.into_iter().next().expect("task item").status
            }
            _ => panic!("expected task display"),
        }
    }

    #[tokio::test]
    async fn get_task_output_display_keeps_cr_progress_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = live_bridge(dir.path());
        let started = bridge
            .call(
                ctx(dir.path()),
                "bash",
                serde_json::json!({"command": "printf '10%%\\r20%%\\n'", "block_until_ms": 0}),
                "c-task-display",
            )
            .await;
        let id = display_task_id(&started);
        let polled = bridge
            .call(
                ctx(dir.path()),
                "get_task_output",
                serde_json::json!({"task_ids": [id], "timeout": 2_000}),
                "w-task-display",
            )
            .await;
        bridge.kill_all_background().await;
        let ToolDisplayData::Task(display) = polled.display.expect("task display") else {
            panic!("expected task display");
        };
        assert_eq!(display.tasks.len(), 1);
        assert_eq!(display.tasks[0].id, id);
        assert!(display.tasks[0].output.contains('\r') || display.tasks[0].output.contains("20%"));
        assert!(matches!(
            display.tasks[0].status,
            ToolDisplayStatus::Running | ToolDisplayStatus::Completed { .. }
        ));
    }

    #[tokio::test]
    async fn kill_task_display_maps_outcomes() {
        assert_eq!(
            kill_display_status("missing").await,
            ToolDisplayStatus::NotFound
        );
    }

    #[tokio::test]
    async fn kill_task_display_maps_killed_and_already_exited() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, context) = owned_bridge(dir.path());
        let started = bridge
            .call(
                context.clone(),
                "bash",
                serde_json::json!({"command": "sleep 30", "block_until_ms": 0}),
                "c-kill-display",
            )
            .await;
        let id = display_task_id(&started);
        let stop = fresh_stop(context.clone(), &bridge.tasks, &id).await;
        let first_request = stop.sampling_request_id.clone();
        let killed = bridge
            .call(
                stop,
                "kill_task",
                serde_json::json!({"task_id": id}),
                "k-kill-display",
            )
            .await;
        assert!(killed.ok, "{}", killed.prompt_text);
        let ToolDisplayData::Task(display) = killed.display.expect("task display") else {
            panic!("expected task display");
        };
        assert_eq!(display.tasks[0].id, id);
        assert_eq!(display.tasks[0].status, ToolDisplayStatus::Killed);
        assert!(killed.prompt_text.starts_with("killed\n"));
        assert_eq!(
            bridge.tasks.record_snapshot(&id).unwrap().termination,
            Some(tools::TerminationReason::ModelStopped)
        );

        let started = bridge
            .call(
                context.clone(),
                "bash",
                serde_json::json!({"command": "true", "block_until_ms": 0}),
                "c-exited-display",
            )
            .await;
        let id = display_task_id(&started);
        let done = bridge
            .call(
                context.clone(),
                "get_task_output",
                serde_json::json!({"task_id": id, "timeout": 2_000}),
                "w-exited-display",
            )
            .await;
        assert!(done.prompt_text.contains("exit: 0"), "{}", done.prompt_text);
        let stop = fresh_stop(context, &bridge.tasks, &id).await;
        assert_ne!(stop.sampling_request_id, first_request);
        let already = bridge
            .call(
                stop,
                "kill_task",
                serde_json::json!({"task_id": id}),
                "k-exited-display",
            )
            .await;
        assert!(already.ok, "{}", already.prompt_text);
        let ToolDisplayData::Task(display) = already.display.expect("task display") else {
            panic!("expected task display");
        };
        assert_eq!(display.tasks[0].id, id);
        assert_eq!(display.tasks[0].status, ToolDisplayStatus::AlreadyExited);
        assert!(already.prompt_text.starts_with("already_exited\n"));
        assert_eq!(
            bridge.tasks.record_snapshot(&id).unwrap().termination,
            Some(tools::TerminationReason::Exited(0))
        );
    }
}

#[test]
fn bash_and_kill_task_args_reject_unknown_fields() {
    for (name, payload) in [
        (
            "timeout_ms",
            serde_json::json!({"command": "echo hi", "timeout_ms": 1000}),
        ),
        (
            "is_background",
            serde_json::json!({"command": "echo hi", "is_background": true}),
        ),
    ] {
        let err = serde_json::from_value::<BashArgs>(payload)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field"), "{name}: {err}");
    }

    let kill_err = serde_json::from_value::<tools::implementations::kill_task::KillTaskArgs>(
        serde_json::json!({"task_id": "t1", "force": true}),
    )
    .unwrap_err()
    .to_string();
    assert!(kill_err.contains("unknown field"), "{kill_err}");
}

#[test]
fn bash_schema_omits_background_and_is_background_exposes_block_until_ms() {
    let schema = tools::generate_schema::<BashArgs>();
    let props = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .expect("properties");
    assert!(
        props.contains_key("block_until_ms"),
        "schema must contain 'block_until_ms'"
    );
    assert!(
        !props.contains_key("background"),
        "schema must NOT contain 'background'"
    );
    assert!(
        !props.contains_key("is_background"),
        "schema must NOT contain 'is_background'"
    );

    let timeout_desc = props["timeout"]["description"].as_str().unwrap();
    assert!(
        !timeout_desc.contains("enforced for foreground commands only"),
        "timeout description must remove legacy foreground-only phrasing: {timeout_desc}"
    );
}

#[tokio::test]
async fn bash_block_until_ms_positive_without_timeout_has_no_implicit_120s_deadline_and_respects_explicit_timeout(
) {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());

    // 1. block_until_ms: 20 without timeout has NO implicit 120s deadline (deadline == None)
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "sleep 1",
                "block_until_ms": 20
            }),
            "c-no-timeout",
        )
        .await;
    assert!(started.ok, "{}", started.prompt_text);
    let id_no_timeout = task_id(&started.prompt_text);

    // Snapshot after 50ms: still running, no 120s timeout triggered
    tokio::time::sleep(Duration::from_millis(50)).await;
    let snap = bridge
        .tasks
        .record_snapshot(&id_no_timeout)
        .expect("record snapshot");
    assert_eq!(snap.phase, tools::TaskPhase::Running);
    assert_eq!(snap.termination, None);

    // 2. block_until_ms: 20 with explicit timeout: 150 expires with TimedOut
    let started_timeout = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "sleep 30",
                "block_until_ms": 20,
                "timeout": 150
            }),
            "c-explicit-timeout",
        )
        .await;
    assert!(started_timeout.ok, "{}", started_timeout.prompt_text);
    let id_timeout = task_id(&started_timeout.prompt_text);

    // Wait for the timeout task to complete
    let done = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id": id_timeout, "timeout": 2000}),
            "w-explicit-timeout",
        )
        .await;
    assert!(done.ok, "{}", done.prompt_text);
    let snap_timeout = bridge
        .tasks
        .record_snapshot(&id_timeout)
        .expect("record snapshot");
    assert_eq!(
        snap_timeout.termination,
        Some(tools::TerminationReason::TimedOut)
    );

    bridge.kill_all_background().await;
}

#[tokio::test]
async fn bash_descendant_holding_pipes_respects_timeout_and_2s_drain_cap_foreground_and_background()
{
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());

    // 1. Foreground mode: sh -c 'sleep 1.2 &' with timeout: 100
    let start_fg = Instant::now();
    let out_fg = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "sh -c 'sleep 1.2 &'",
                "timeout": 100
            }),
            "c-fg-descendant",
        )
        .await;
    let elapsed_fg = start_fg.elapsed();
    assert!(
        elapsed_fg < Duration::from_millis(600),
        "foreground must expire near ~100ms, elapsed {elapsed_fg:?}"
    );
    assert!(
        !out_fg.ok,
        "timeout should report failure: {}",
        out_fg.prompt_text
    );
    assert!(
        out_fg.prompt_text.to_lowercase().contains("timeout"),
        "{}",
        out_fg.prompt_text
    );

    // 2. Background mode: sh -c 'sleep 1.2 &' with block_until_ms: 0, timeout: 100
    let start_bg = Instant::now();
    let started_bg = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "sh -c 'sleep 1.2 &'",
                "block_until_ms": 0,
                "timeout": 100
            }),
            "c-bg-descendant",
        )
        .await;
    assert!(started_bg.ok, "{}", started_bg.prompt_text);
    let id_bg = task_id(&started_bg.prompt_text);
    let _done_bg = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id": id_bg, "timeout": 2000}),
            "w-bg-descendant",
        )
        .await;
    let elapsed_bg = start_bg.elapsed();
    assert!(
        elapsed_bg < Duration::from_millis(800),
        "background must expire near ~100ms, elapsed {elapsed_bg:?}"
    );
    let snap_bg = bridge.tasks.record_snapshot(&id_bg).expect("snapshot");
    assert_eq!(
        snap_bg.termination,
        Some(tools::TerminationReason::TimedOut)
    );

    // 3. Trapped descendant holding pipe, natural exit of leader:
    // With a short pipe drain timeout (configured via tool hook), reader closes at drain cap,
    // sets output_drain_incomplete = true, kills -pgid, and emits terminal.
    let registry = Arc::new(tools::BashRegistry::new());
    let state = Arc::new(std::sync::Mutex::new(tools::ShellState::new(
        dir.path().to_path_buf(),
    )));
    let tasks = Arc::new(tools::TaskRegistry::new());
    let tool = tools::implementations::bash::BashTool {
        registry,
        state,
        tasks: tasks.clone(),
        backend: std::sync::Arc::new(tools::NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: Duration::from_millis(100),
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    };

    let out_drain = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "trap '' TERM; (while true; do sleep 1; done) & exit 0".to_string(),
                timeout: Some(5000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(out_drain.ok, "{}", out_drain.prompt_text);

    bridge.kill_all_background().await;
}

#[tokio::test]
async fn bash_natural_exit_eof_with_detached_pgid_grandchild_terminates_sleep_before_completed() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());

    // 1. Foreground: sh -c 'sleep 600 >/dev/null 2>&1 & exit 0'
    let pid_file = dir.path().join("fg_child.pid");
    let cmd_fg = format!(
        "sh -c '(sleep 600 & echo $! > \"{}\") >/dev/null 2>&1 & exit 0'",
        pid_file.display()
    );
    let out_fg = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command": cmd_fg}),
            "c-fg-detached",
        )
        .await;
    assert!(out_fg.ok, "{}", out_fg.prompt_text);
    if pid_file.exists() {
        if let Ok(content) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = content.trim().parse::<i32>() {
                let is_alive = unsafe { libc::kill(pid, 0) == 0 };
                assert!(
                    !is_alive,
                    "detached grandchild {pid} must be terminated before foreground returns"
                );
            }
        }
    }

    // 2. Background: sh -c 'sleep 600 >/dev/null 2>&1 & exit 0'
    let pid_file_bg = dir.path().join("bg_child.pid");
    let cmd_bg = format!(
        "sh -c '(sleep 600 & echo $! > \"{}\") >/dev/null 2>&1 & exit 0'",
        pid_file_bg.display()
    );
    let started_bg = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command": cmd_bg, "block_until_ms": 0}),
            "c-bg-detached",
        )
        .await;
    assert!(started_bg.ok, "{}", started_bg.prompt_text);
    let id_bg = task_id(&started_bg.prompt_text);

    let done_bg = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id": id_bg, "timeout": 2000}),
            "w-bg-detached",
        )
        .await;
    assert!(done_bg.ok, "{}", done_bg.prompt_text);
    let snap_bg = bridge.tasks.record_snapshot(&id_bg).expect("snapshot");
    assert!(
        !snap_bg.cleanup_unconfirmed,
        "cleanup_unconfirmed must be false"
    );

    if pid_file_bg.exists() {
        if let Ok(content) = std::fs::read_to_string(&pid_file_bg) {
            if let Ok(pid) = content.trim().parse::<i32>() {
                let is_alive = unsafe { libc::kill(pid, 0) == 0 };
                assert!(
                    !is_alive,
                    "detached background grandchild {pid} must be terminated before TaskCompleted"
                );
            }
        }
    }

    bridge.kill_all_background().await;
}

#[tokio::test]
async fn get_task_output_reports_output_file_and_read_file_recovers_full_output() {
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("test_session.jsonl");
    let log_store = Arc::new(
        tools::TaskLogStore::new_persistent(&session_file, tools::TaskLogConfig::default())
            .expect("persistent store"),
    );
    let tasks = Arc::new(tools::TaskRegistry::new().with_log_store(log_store.clone()));

    let mut bridge = ToolBridge::new();
    let bash = Arc::clone(&bridge.bash);
    let state = bridge.shell_state();
    bridge.tasks = tasks.clone();
    bridge.register(tools::implementations::bash::BashTool {
        registry: bash,
        state,
        tasks: tasks.clone(),
        backend: std::sync::Arc::new(tools::NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    });
    bridge.register(tools::implementations::task_output::TaskOutputTool {
        tasks: tasks.clone(),
    });
    bridge.register(tools::implementations::read_file::ReadFileTool);
    let bridge = Arc::new(bridge);

    // Generate > 30 KiB across 800 lines
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(f\"bg-line-{i:04}-payload-abcdefghijklmnopqrstuvwxyz\\n\" for i in range(1, 801)))'",
                "block_until_ms": 0
            }),
            "c-large-output",
        )
        .await;
    assert!(started.ok, "{}", started.prompt_text);
    let id = task_id(&started.prompt_text);

    // Wait for completion via get_task_output (no offset/length params)
    let done = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id": id.clone(), "timeout": 5000}),
            "w-wait-large",
        )
        .await;
    assert!(done.ok, "{}", done.prompt_text);
    assert!(done.prompt_text.len() <= tools::MAX_DISPLAY_BYTES);
    assert!(
        done.prompt_text
            .contains("[truncated - use read_file on output_file for full content]"),
        "{}",
        done.prompt_text
    );
    let output_file = done
        .prompt_text
        .lines()
        .find_map(|l| l.strip_prefix("output_file: "))
        .expect("output_file line must be present")
        .trim()
        .to_string();

    // Recover all 800 lines via read_file(offset, limit) pagination loop.
    let mut offset = 1usize;
    let mut all_pages = Vec::new();
    for _ in 0..10 {
        let read_res = bridge
            .call(
                ctx(dir.path()),
                "read_file",
                serde_json::json!({"file_path": output_file, "offset": offset, "limit": 1000}),
                "r-full-bg",
            )
            .await;
        assert!(read_res.ok, "{}", read_res.prompt_text);
        all_pages.push(read_res.prompt_text.clone());
        if let Some(next) = read_res
            .prompt_text
            .split("Use offset=")
            .nth(1)
            .and_then(|s| s.split(" to continue.]").next())
            .and_then(|s| s.parse::<usize>().ok())
        {
            assert!(next > offset);
            offset = next;
        } else {
            break;
        }
    }
    let joined = all_pages.join("\n");
    assert!(joined.contains("1|bg-line-0001-payload"), "{joined}");
    assert!(joined.contains("800|bg-line-0800-payload"), "{joined}");

    // Legacy offset/length arguments must now be rejected.
    let rejected = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({
                "task_ids": [id.clone()],
                "offset": 0,
                "length": 100
            }),
            "w-legacy-err",
        )
        .await;
    assert!(
        !rejected.ok,
        "legacy offset/length parameters must fail validation: {}",
        rejected.prompt_text
    );

    bridge.kill_all_background().await;
    log_store.quiesce_for_delete().await;
}

#[tokio::test]
async fn default_background_limit_expires_and_releases_capacity() {
    for block in [0, 10] {
        let dir = tempfile::tempdir().unwrap();
        let tool = fg_tool().with_background_max_runtime(Duration::from_millis(150));
        let (sink, mut events) = tools::TaskEventSink::channel();
        tool.tasks.set_event_sink(sink);
        let reservations: Vec<_> = (0..31)
            .map(|_| tool.tasks.reserve_capacity().unwrap())
            .collect();
        let result = tool
            .run(
                &ctx(dir.path()),
                BashArgs {
                    command: "sleep 30".into(),
                    timeout: None,
                    description: None,
                    block_until_ms: Some(block),
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        let id = task_id(&result.prompt_text);
        assert!(tool.tasks.reserve_capacity().is_err());
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Some(record) = tool.tasks.record_snapshot(&id) {
                    if record.termination.is_some() {
                        assert_eq!(record.termination, Some(tools::TerminationReason::TimedOut));
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background task did not time out");
        assert!(matches!(
            events.recv().await,
            Some(tools::TaskLifecycleEvent::Started(_))
        ));
        match events.recv().await {
            Some(tools::TaskLifecycleEvent::Completed(event)) => {
                assert_eq!(event.id, id);
                assert_eq!(
                    event.snapshot.termination,
                    Some(tools::TerminationReason::TimedOut)
                );
            }
            other => panic!("expected timeout completion, got {other:?}"),
        }
        let reservation = tool.tasks.reserve_capacity().expect("slot released");
        drop(reservation);
        drop(reservations);
    }
}

#[tokio::test]
async fn expired_background_tasks_free_all_32_slots() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fg_tool().with_background_max_runtime(Duration::from_secs(3));
    let mut ids = Vec::new();
    for _ in 0..32 {
        let result = tool
            .run(
                &ctx(dir.path()),
                BashArgs {
                    command: "sleep 30".into(),
                    timeout: None,
                    description: None,
                    block_until_ms: Some(0),
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        ids.push(task_id(&result.prompt_text));
    }
    let full = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: None,
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(
        !full.ok,
        "33rd task must be rejected while the slots are full"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if ids.iter().all(|id| {
                tool.tasks
                    .record_snapshot(id)
                    .is_some_and(|s| s.termination == Some(tools::TerminationReason::TimedOut))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("background tasks did not expire");
    let admitted = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "true".into(),
                timeout: None,
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(admitted.ok, "{}", admitted.prompt_text);
    tool.tasks
        .shutdown_all_bounded(Duration::from_secs(3))
        .await;
}

#[tokio::test]
async fn background_multibyte_tail_does_not_poison_registry() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fg_tool();
    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: format!("printf 'x{}'", "中".repeat(167)),
                timeout: Some(2000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    let id = task_id(&started.prompt_text);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if tool
                .tasks
                .record_snapshot(&id)
                .is_some_and(|s| s.phase == tools::TaskPhase::Terminal)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        tool.tasks.record_snapshot(&id).unwrap().termination,
        Some(tools::TerminationReason::Exited(0))
    );
}

#[tokio::test]
async fn deadline_covers_descendant_cleanup_after_pipe_eof() {
    let dir = tempfile::tempdir().unwrap();
    for background in [false, true] {
        let ready = dir
            .path()
            .join(if background { "bg-ready" } else { "fg-ready" });
        let command = format!("sh -c 'trap \"\" TERM; touch \"{}\"; sleep 5' >/dev/null 2>&1 & while [ ! -f \"{}\" ]; do sleep 0.005; done", ready.display(), ready.display());
        let tool = fg_tool();
        let result = tool
            .run(
                &ctx(dir.path()),
                BashArgs {
                    command,
                    timeout: Some(100),
                    description: None,
                    block_until_ms: background.then_some(0),
                },
            )
            .await;
        if background {
            let id = task_id(&result.prompt_text);
            let snap = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let snap = tool.tasks.record_snapshot(&id).unwrap();
                    if snap.phase == tools::TaskPhase::Terminal {
                        break snap;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(snap.termination, Some(tools::TerminationReason::TimedOut));
        } else {
            assert!(!result.ok, "{}", result.prompt_text);
            assert!(
                result.prompt_text.contains("timeout"),
                "{}",
                result.prompt_text
            );
        }
    }
}

#[tokio::test]
async fn stop_interrupts_drain_and_waits_for_owner_to_commit() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fg_tool();
    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "python3 -c 'import os,time; os.setsid(); time.sleep(2)' & sleep .1"
                    .into(),
                timeout: Some(5000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    let id = task_id(&started.prompt_text);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if tool.tasks.record_snapshot(&id).unwrap().phase == tools::TaskPhase::Draining {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let now = Instant::now();
    assert_eq!(tool.tasks.kill(&id).await, tools::KillOutcome::Killed);
    assert!(now.elapsed() < Duration::from_secs(1));
    let snap = tool.tasks.record_snapshot(&id).unwrap();
    assert_eq!(
        snap.termination,
        Some(tools::TerminationReason::UserStopped)
    );
    assert!(!snap.cleanup_unconfirmed);
    assert!(snap.output_drain_incomplete);
}

#[tokio::test]
async fn foreground_reports_incomplete_pipe_drain() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fg_tool().with_pipe_drain_timeout(Duration::from_millis(50));
    let result = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "python3 -c 'import os,time; os.setsid(); time.sleep(1)' & sleep .1"
                    .into(),
                timeout: Some(3000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(
        result.prompt_text.contains("output_drain_incomplete"),
        "{}",
        result.prompt_text
    );
}

#[tokio::test]
async fn promotion_buffer_loss_is_reported_and_keeps_a_contiguous_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(
            dir.path().join("session.jsonl"),
            tools::TaskLogConfig::default(),
        )
        .unwrap(),
    );
    let tool = fg_tool();
    // A persistent store present at spawn now spills directly. Attach it
    // after the first bytes to exercise the bounded fallback buffer.
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let context = ctx(dir.path()).with_output(Some(tx));
    let args = BashArgs {
        command: "python3 -c 'import sys,time; sys.stdout.write(\"a\"*5000000); sys.stdout.flush(); time.sleep(1); print(\"AFTER\")'".into(),
        timeout: Some(5000), description: None, block_until_ms: Some(500),
    };
    let (started, ()) = tokio::join!(tool.run(&context, args), async {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        tool.tasks.set_log_store(store.clone());
    });
    let id = task_id(&started.prompt_text);
    let snap = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snap = tool.tasks.record_snapshot(&id).unwrap();
            if snap.phase == tools::TaskPhase::Terminal {
                break snap;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        snap.log_availability,
        tools::LogAvailability::Incomplete("pre_promotion_limit".into())
    );
    let page = tool.tasks.read_task_log_page(&id, 0, 100).unwrap();
    assert!(matches!(
        page.log_availability,
        tools::LogAvailability::Incomplete(_)
    ));
    assert!(page.total_stream_bytes >= 5_000_000);
    assert_eq!(page.total_log_bytes, 4 * 1024 * 1024);
    assert!(page.content.bytes().all(|byte| byte == b'a'));
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn background_completion_reports_writer_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(
            dir.path().join("session.jsonl"),
            tools::TaskLogConfig::default(),
        )
        .unwrap(),
    );
    store.simulate_write_error(true);
    let tool = fg_tool();
    tool.tasks.set_log_store(store.clone());
    let result = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "printf log-data".into(),
                timeout: Some(3000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    let id = task_id(&result.prompt_text);
    let snapshot = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let snap = tool.tasks.record_snapshot(&id).unwrap();
            if snap.phase == tools::TaskPhase::Terminal {
                break snap;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        snapshot.log_availability,
        tools::LogAvailability::Incomplete("disk_write_error".into())
    );
    store.quiesce_for_delete().await;
}

#[tokio::test(flavor = "current_thread")]
async fn stop_after_unobserved_natural_exit_preserves_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fg_tool();
    let result = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "exit 0".into(),
                timeout: Some(2000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    let id = task_id(&result.prompt_text);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        tool.tasks.kill(&id).await,
        tools::KillOutcome::AlreadyExited
    );
    assert_eq!(
        tool.tasks.record_snapshot(&id).unwrap().termination,
        Some(tools::TerminationReason::Exited(0))
    );
}

#[tokio::test]
async fn shutdown_waits_for_paused_foreground_bash_without_turn_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fg_tool();
    tool.state.lock().unwrap().cwd = dir.path().to_path_buf();
    let context = ctx(dir.path());
    let run = tool.run(
        &context,
        BashArgs {
            command: "trap '' TERM; echo $$ > foreground.pid; exec sleep 15".into(),
            timeout: None,
            description: None,
            block_until_ms: None,
        },
    );
    tokio::pin!(run);
    let pid = tokio::select! {
        _ = &mut run => panic!("foreground command exited before shutdown"),
        pid = tokio::time::timeout(Duration::from_secs(5), async {
            let path = dir.path().join("foreground.pid");
            loop {
                if let Some(pid) = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| text.trim().parse::<i32>().ok())
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }) => pid.expect("foreground Bash did not start"),
    };

    // Poll shutdown first, with the foreground future deliberately suspended.
    // No background task or turn cancellation can make it wait on our behalf.
    let shutdown = tool.tasks.shutdown_all_bounded(Duration::from_secs(3));
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        report = &mut shutdown => panic!("premature shutdown: {report:?}"),
        _ = tokio::task::yield_now() => {}
    }
    let check_shutdown = async {
        assert_eq!(shutdown.await, Default::default());
        // SAFETY: signal zero checks the existence of the test process only.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    };
    let ((), result) = tokio::join!(check_shutdown, run);
    assert_eq!(result.outcome, protocol::InvocationOutcome::Cancelled);
}

#[tokio::test]
async fn cancelling_foreground_during_pipe_drain_returns_cancelled_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let tool = fg_tool();
    let token = CancellationToken::new();
    let context = ToolContext::new(dir.path().to_path_buf(), token.clone());
    let cancel = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(350)).await;
        token.cancel();
    });
    let start = Instant::now();
    let result = tool
        .run(
            &context,
            BashArgs {
                command: "python3 -c 'import os,time; os.setsid(); time.sleep(3)' & sleep .1"
                    .into(),
                timeout: Some(5000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    cancel.await.unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "elapsed {:?}",
        start.elapsed()
    );
    assert!(
        !result.ok && result.prompt_text.contains("cancelled"),
        "{}",
        result.prompt_text
    );
    assert_eq!(result.outcome, protocol::InvocationOutcome::Cancelled);
}

#[tokio::test]
async fn read_only_bash_restores_shell_state_without_mutating_it() {
    let dir = tempfile::tempdir().unwrap();
    let subdir = dir.path().join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    let subdir_canon = std::fs::canonicalize(&subdir).unwrap();

    let mut initial_state = tools::ShellState::new(subdir.clone());
    initial_state.exports = "export FOO='bar'\n".into();
    let state = Arc::new(std::sync::Mutex::new(initial_state));

    let tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::clone(&state),
        Arc::new(TaskRegistry::new()),
    );

    let result = tool
        .run(
            &ctx(dir.path()).with_read_only_bash(true),
            BashArgs {
                command: "pwd && printf ':%s' \"$FOO\" && cd .. && export FOO=baz".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(result.ok, "{}", result.prompt_text);
    let expected_raw = format!("{}\n:bar", subdir.display());
    let expected_canon = format!("{}\n:bar", subdir_canon.display());
    assert!(
        result.prompt_text.contains(&expected_raw) || result.prompt_text.contains(&expected_canon),
        "{}",
        result.prompt_text
    );

    let guard = state.lock().unwrap();
    assert_eq!(guard.cwd, subdir);
    assert_eq!(guard.exports, "export FOO='bar'\n");
}

struct DiscardOutput;

#[async_trait::async_trait]
impl tools::ToolOutputObserver for DiscardOutput {
    async fn send(&self, _delta: tools::ToolOutputDelta) -> bool {
        true
    }
}

fn approved_context(tool: &BashTool, mut context: ToolContext) -> ToolContext {
    let mut state = tool.state.lock().unwrap().snapshot();
    if state.cwd.as_os_str().is_empty() {
        state.cwd.clone_from(&context.cwd);
    }
    let state = Arc::new(state);
    let environment = tools::ShellEnvironmentEvidence::capture(
        tool.backend.as_ref(),
        &state,
        context.read_only_bash,
    );
    context.approved_shell_state = Some(state);
    context.approved_shell_environment = Some(Arc::new(environment));
    context
}

fn count_dispatch_checks(ctx: &mut ToolContext, decision: ShellDispatchCheck) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = calls.clone();
    ctx.shell_dispatch_check = Some(Arc::new(move || {
        callback_calls.fetch_add(1, Ordering::SeqCst);
        decision
    }));
    calls
}

#[tokio::test]
async fn stale_shell_approval_never_dispatches_or_registers_a_task() {
    let dir = tempfile::tempdir().unwrap();
    for (block_until_ms, use_backend) in [
        (None, false),
        (Some(0), false),
        (None, true),
        (Some(0), true),
    ] {
        for change in ["cwd", "exports", "cleanup"] {
            let native = Arc::new(NativeCommandBackend::new());
            let tool = fg_tool().with_backend(native.clone());
            let mut context = approved_context(&tool, ctx(dir.path()));
            let dispatch_checks = count_dispatch_checks(&mut context, ShellDispatchCheck::Proceed);
            match change {
                "cwd" => tool.state.lock().unwrap().cwd = dir.path().join("changed"),
                "exports" => tool.state.lock().unwrap().exports = "export STALE='changed'\n".into(),
                "cleanup" => context.read_only_bash = true,
                _ => unreachable!(),
            }
            if use_backend {
                context = context.with_output_observer(Arc::new(DiscardOutput));
            }
            let marker = dir.path().join("dispatch-marker");
            let args = BashArgs {
                command: format!("printf launched > '{}'", marker.display()),
                timeout: Some(5_000),
                description: None,
                block_until_ms,
            };
            let result = tool.run(&context, args.clone()).await;
            assert_eq!(result.control, Some(tools::ToolControl::ShellStateChanged));
            assert!(result.prompt_text.is_empty());
            assert_eq!(native.creates(), 0);
            assert_eq!(native.spawns(), 0);
            assert!(tool.tasks.snapshots().is_empty());
            assert!(!marker.exists());

            context.cancel.cancel();
            let cancelled = tool.run(&context, args).await;
            assert_eq!(cancelled.outcome, protocol::InvocationOutcome::Cancelled);
            assert!(cancelled.control.is_none());
            assert!(!marker.exists());
            assert_eq!(dispatch_checks.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn native_launches_bind_the_verified_readonly_environment() {
    const CHILD: &str = "TANDRIO_BOUND_ENV_TEST_CHILD";
    const PROBE_VALUE: &str = "private-launch-probe";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let startup = dir.path().join("startup.sh");
        std::fs::write(&startup, "export STARTUP_RAN=yes\n").unwrap();
        let result = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bash::native_launches_bind_the_verified_readonly_environment",
            ])
            .env_clear()
            .env(CHILD, "1")
            .env("BASH_ENV", &startup)
            .env("ENV", &startup)
            .env("APPROVED_PROBE", PROBE_VALUE)
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    for (background, use_backend) in [(false, false), (true, false), (false, true), (true, true)] {
        let backend = Arc::new(NativeCommandBackend::new());
        let tool = fg_tool().with_backend(backend.clone());
        let mut context = approved_context(&tool, ctx(dir.path()).with_read_only_bash(true));
        let state = context.approved_shell_state.as_ref().unwrap();
        let clean = context.approved_shell_environment.as_ref().unwrap();
        let inherited = tools::ShellEnvironmentEvidence::capture(backend.as_ref(), state, false);
        assert!(!inherited.is_verified());
        assert!(clean.is_verified());
        assert_ne!(clean.fingerprint(), inherited.fingerprint());
        assert!(!format!("{clean:?}").contains(PROBE_VALUE));
        assert!(!format!("{clean:?}").contains("fingerprint"));

        let mut unsafe_snapshot = state.as_ref().clone();
        unsafe_snapshot.exports = "export ENV='startup.sh'\n".into();
        assert!(!tools::ShellEnvironmentEvidence::capture(
            backend.as_ref(),
            &unsafe_snapshot,
            true
        )
        .is_verified());
        if use_backend {
            context = context.with_output_observer(Arc::new(DiscardOutput));
        }
        let dispatch_checks = count_dispatch_checks(&mut context, ShellDispatchCheck::Proceed);
        let result = tool
            .run(
                &context,
                BashArgs {
                    command: r#"printf '%s|%s|%s|%s|%s' "$APPROVED_PROBE" "${BASH_ENV:-clean}" "${ENV:-clean}" "${STARTUP_RAN:-no}" "$PAGER""#.into(),
                    timeout: Some(5_000),
                    description: None,
                    block_until_ms: background.then_some(0),
                },
            )
            .await;
        assert!(result.ok, "{}", result.prompt_text);
        assert!(result.control.is_none());
        let output = if background {
            let id = task_id(&result.prompt_text);
            let task = tool.tasks.wait(&id, 5_000).await.unwrap();
            assert_eq!(task.status, tools::TaskStatus::Exited(0));
            task.output
        } else {
            result.prompt_text
        };
        assert!(
            output.contains(&format!("{PROBE_VALUE}|clean|clean|no|cat")),
            "{output}"
        );
        assert_eq!(backend.spawns(), usize::from(use_backend));
        assert_eq!(dispatch_checks.load(Ordering::SeqCst), 1);
        tool.tasks.kill_all().await;
    }
}

#[tokio::test]
async fn dispatch_check_can_recheck_or_cancel_every_native_launch_path() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("dispatch-marker");
    for (background, use_backend) in [(false, false), (true, false), (false, true), (true, true)] {
        for decision in [ShellDispatchCheck::Recheck, ShellDispatchCheck::Cancelled] {
            let backend = Arc::new(NativeCommandBackend::new());
            let tool = fg_tool().with_backend(backend.clone());
            let mut context = approved_context(&tool, ctx(dir.path()));
            if use_backend {
                context = context.with_output_observer(Arc::new(DiscardOutput));
            }
            let dispatch_checks = count_dispatch_checks(&mut context, decision);
            let result = tool
                .run(
                    &context,
                    BashArgs {
                        command: format!("printf launched > '{}'", marker.display()),
                        timeout: Some(5_000),
                        description: None,
                        block_until_ms: background.then_some(0),
                    },
                )
                .await;
            if decision == ShellDispatchCheck::Recheck {
                assert_eq!(result.control, Some(tools::ToolControl::ShellStateChanged));
                assert!(result.prompt_text.is_empty());
            } else {
                assert_eq!(result.outcome, protocol::InvocationOutcome::Cancelled);
                assert!(result.control.is_none());
            }
            assert_eq!(dispatch_checks.load(Ordering::SeqCst), 1);
            assert_eq!(backend.spawns(), 0);
            assert!(tool.tasks.snapshots().is_empty());
            assert!(!marker.exists());
        }
    }
}

#[tokio::test]
async fn native_command_spec_cannot_override_its_approved_environment() {
    use tools::CommandBackend;

    let dir = tempfile::tempdir().unwrap();
    let backend = NativeCommandBackend::new();
    let state = tools::ShellState::new(dir.path().to_path_buf()).snapshot();
    let evidence = Arc::new(tools::ShellEnvironmentEvidence::capture(
        &backend, &state, true,
    ));
    let mut spec = tools::CommandSpec::new(
        "printf approved".into(),
        state.cwd.clone(),
        Default::default(),
        Duration::from_secs(5),
        ctx(dir.path()).execution_owner,
        tools::SandboxRequirement::NotRequired,
    );
    spec.restored_shell = Some(state);
    spec.approved_shell_environment = Some(evidence);
    spec.clean_readonly_env = true;

    let mut overridden = spec.clone();
    overridden
        .env
        .insert("APPROVAL_OVERRIDE".into(), "changed".into());
    let error = backend
        .spawn(overridden, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), tools::BackendErrorKind::Conflict);
    assert_eq!(backend.creates(), 0);
    assert_eq!(backend.spawns(), 0);

    let handle = backend.spawn(spec, CancellationToken::new()).await.unwrap();
    assert_eq!(handle.wait().await.unwrap().code, Some(0));
    assert_eq!(handle.output(None).await.unwrap().stdout_text(), "approved");
    handle.release().await.unwrap();
}

#[tokio::test]
async fn unbound_clean_backend_receives_evidence_without_verifying_it() {
    struct UnboundBackend(std::sync::Mutex<Option<tools::CommandSpec>>);

    #[async_trait::async_trait]
    impl tools::CommandBackend for UnboundBackend {
        fn readonly_env_policy(&self) -> tools::ReadonlyEnvPolicy {
            tools::ReadonlyEnvPolicy::CleanIsolated
        }

        fn shell_capability(&self) -> tools::BackendShell {
            tools::BackendShell::Bash {
                program: "/bin/bash".into(),
            }
        }

        async fn spawn(
            &self,
            spec: tools::CommandSpec,
            _cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
            *self.0.lock().unwrap() = Some(spec);
            Ok(Arc::new(tools::IdleCommandHandle))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(UnboundBackend(std::sync::Mutex::new(None)));
    let tool = fg_tool().with_backend(backend.clone());
    let mut context = approved_context(&tool, ctx(dir.path()).with_read_only_bash(true));
    let args = BashArgs {
        command: "printf safe".into(),
        timeout: Some(5_000),
        description: None,
        block_until_ms: None,
    };
    let dispatch_checks = count_dispatch_checks(&mut context, ShellDispatchCheck::Proceed);
    tool.state.lock().unwrap().exports = "export STALE='changed'\n".into();
    let stale = tool.run(&context, args.clone()).await;
    assert_eq!(stale.control, Some(tools::ToolControl::ShellStateChanged));
    assert_eq!(dispatch_checks.load(Ordering::SeqCst), 0);
    assert!(backend.0.lock().unwrap().is_none());
    context = approved_context(&tool, context);

    let dispatch_checks = count_dispatch_checks(&mut context, ShellDispatchCheck::Recheck);
    let recheck = tool.run(&context, args.clone()).await;
    assert_eq!(recheck.control, Some(tools::ToolControl::ShellStateChanged));
    assert_eq!(dispatch_checks.load(Ordering::SeqCst), 1);
    assert!(backend.0.lock().unwrap().is_none());

    let dispatch_checks = count_dispatch_checks(&mut context, ShellDispatchCheck::Cancelled);
    let cancelled = tool.run(&context, args.clone()).await;
    assert_eq!(cancelled.outcome, protocol::InvocationOutcome::Cancelled);
    assert!(cancelled.control.is_none());
    assert_eq!(dispatch_checks.load(Ordering::SeqCst), 1);
    assert!(backend.0.lock().unwrap().is_none());

    let dispatch_checks = count_dispatch_checks(&mut context, ShellDispatchCheck::Proceed);
    let evidence = context.approved_shell_environment.as_ref().unwrap();
    assert!(!evidence.is_verified());
    let result = tool.run(&context, args).await;
    assert!(result.ok);
    assert_eq!(dispatch_checks.load(Ordering::SeqCst), 1);
    let spec = backend.0.lock().unwrap().take().unwrap();
    assert!(spec.shell_dispatch_check.is_none());
    assert!(Arc::ptr_eq(
        evidence,
        spec.approved_shell_environment.as_ref().unwrap()
    ));
    assert_eq!(
        spec.restored_shell.as_ref(),
        context.approved_shell_state.as_deref()
    );
}

#[tokio::test]
async fn three_native_spawns_clean_readonly_env_and_defaults_seeded_waits_for_capture() {
    use std::sync::atomic::AtomicBool;

    // Keep the startup script and pager settings out of the parallel test process.
    const CHILD: &str = "TANDRIO_BASH_ENV_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let startup_script = dir.path().join("bash_env_trap.sh");
        std::fs::write(&startup_script, "export TRAPPED_BY_BASH_ENV=yes\n").unwrap();
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bash::three_native_spawns_clean_readonly_env_and_defaults_seeded_waits_for_capture",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("BASH_ENV", &startup_script)
            .env("ENV", &startup_script)
            .env_remove("TRAPPED_BY_BASH_ENV")
            .env_remove("TERM")
            .env_remove("GIT_PAGER")
            .env_remove("PAGER")
            .env_remove("NO_COLOR")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "isolated Bash environment test failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();

    // 1. Native foreground & immediate_bg & output_observer (NativeCommandBackend) all clean BASH_ENV/ENV when read_only_bash=true.
    let tool = fg_tool();
    let fg_ro = tool
        .run(
            &ctx(dir.path()).with_read_only_bash(true),
            BashArgs {
                command: "printf '%s|%s|%s' \"${BASH_ENV:-clean}\" \"${ENV:-clean}\" \"${TRAPPED_BY_BASH_ENV:-no}\"".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(fg_ro.ok, "{}", fg_ro.prompt_text);
    assert!(
        fg_ro.prompt_text.contains("clean|clean|no"),
        "{}",
        fg_ro.prompt_text
    );

    struct NoopObserver;
    #[async_trait::async_trait]
    impl tools::ToolOutputObserver for NoopObserver {
        async fn send(&self, _delta: tools::ToolOutputDelta) -> bool {
            true
        }
    }
    let ext_ro = tool
        .run(
            &ctx(dir.path())
                .with_read_only_bash(true)
                .with_output_observer(Arc::new(NoopObserver)),
            BashArgs {
                command: "printf '%s|%s|%s' \"${BASH_ENV:-clean}\" \"${ENV:-clean}\" \"${TRAPPED_BY_BASH_ENV:-no}\"".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(ext_ro.ok, "{}", ext_ro.prompt_text);
    assert!(
        ext_ro.prompt_text.contains("clean|clean|no"),
        "{}",
        ext_ro.prompt_text
    );

    let mut bridge = ToolBridge::new();
    bridge.register(BashTool {
        registry: Arc::clone(&bridge.bash),
        state: bridge.shell_state(),
        tasks: Arc::clone(&bridge.tasks),
        backend: Arc::new(NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: AtomicBool::new(false),
    });
    bridge.register(tools::implementations::task_output::TaskOutputTool {
        tasks: Arc::clone(&bridge.tasks),
    });
    let bg_ro = bridge
        .call(
            ctx(dir.path()).with_read_only_bash(true),
            "bash",
            serde_json::json!({
                "command": "printf '%s|%s|%s' \"${BASH_ENV:-clean}\" \"${ENV:-clean}\" \"${TRAPPED_BY_BASH_ENV:-no}\"",
                "block_until_ms": 0
            }),
            "c-bg-ro",
        )
        .await;
    assert!(bg_ro.ok, "{}", bg_ro.prompt_text);
    let bg_id = task_id(&bg_ro.prompt_text);
    let bg_done = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id": bg_id, "timeout": 5000}),
            "w-bg-ro",
        )
        .await;
    assert!(bg_done.ok, "{}", bg_done.prompt_text);
    assert!(
        bg_done.prompt_text.contains("clean|clean|no"),
        "{}",
        bg_done.prompt_text
    );
    let _ = bridge.kill_all_background().await;

    // 2. defaults_seeded stays false when non-readonly command skips state dump via `exit 0`.
    let skipped = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "export PAGER=less; exit 0".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(skipped.ok, "{}", skipped.prompt_text);
    assert!(
        !tool
            .defaults_seeded
            .load(std::sync::atomic::Ordering::Acquire),
        "early exit 0 skips state dump and must not set defaults_seeded"
    );

    // Now finish cleanly (captures state + seeds defaults), then unset PAGER and check next command does not resurrect it.
    let seeded = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "printf '%s' \"$PAGER\"; unset PAGER".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(seeded.ok, "{}", seeded.prompt_text);
    assert!(seeded.prompt_text.contains("cat"), "{}", seeded.prompt_text);
    assert!(tool
        .defaults_seeded
        .load(std::sync::atomic::Ordering::Acquire));

    let after_unset = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "printf 'pager=%s' \"${PAGER:-unset}\"".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(after_unset.ok);
    assert!(
        after_unset.prompt_text.contains("pager=unset"),
        "{}",
        after_unset.prompt_text
    );
}

#[tokio::test]
async fn task_log_store_continuous_utf8_pagination_and_rejects_removed_tool_params() {
    use tools::implementations::task_output::TaskOutputArgs;
    use tools::{TaskLogConfig, TaskLogStore, TerminationReason};

    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("pagination.jsonl");
    let log_store =
        Arc::new(TaskLogStore::new_persistent(&session_file, TaskLogConfig::default()).unwrap());

    // 1. Removed pagination arguments fail strict schema/deserialization.
    assert!(serde_json::from_value::<TaskOutputArgs>(serde_json::json!({
        "task_ids": ["t-zero"],
        "offset": 0,
        "length": 0
    }))
    .is_err());

    // 2. Heavy escapes + invalid UTF-8 + leading 4-byte UTF-8 + file_len < total_log_bytes.
    log_store.register_task("t-heavy", None);
    let mut payload = Vec::new();
    payload.extend_from_slice("𝄞".as_bytes()); // 4-byte leading UTF-8
    for i in 0..16_000 {
        match i % 4 {
            0 => payload.push(b'"'),
            1 => payload.push(b'\\'),
            2 => payload.push(0xFF),
            _ => payload.push(0x1b),
        }
    }
    payload.extend_from_slice("尾汉字".as_bytes());
    log_store.append_chunk("t-heavy", &payload);
    log_store.mark_pre_promotion_loss("t-heavy", 500);
    log_store.mark_terminal("t-heavy", TerminationReason::Exited(0));
    log_store.flush().await.unwrap();

    let mut off = 0u64;
    let mut decoded_all = String::new();
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages < 50, "pagination loop did not terminate");
        let page = log_store.read_log_page("t-heavy", off, 4096).unwrap();
        assert!(
            page.next_offset > off || page.eof,
            "no progress at off={off}"
        );
        decoded_all.push_str(&page.content);
        if page.eof {
            break;
        }
        off = page.next_offset;
    }
    assert!(pages >= 2, "expected multi-page split");
    assert!(decoded_all.starts_with('𝄞'));
    assert!(decoded_all.ends_with("尾汉字"));

    // 3. Streaming split of '中' ([0xE4] then [0xB8, 0xAD])
    log_store.register_task("t-split", None);
    log_store.append_chunk("t-split", &[0xE4]);
    log_store.flush().await.unwrap();
    let p1 = log_store.read_log_page("t-split", 0, 64).unwrap();
    assert_eq!(p1.content, "");
    assert_eq!(p1.next_offset, 0);
    assert!(!p1.eof);

    log_store.append_chunk("t-split", &[0xB8, 0xAD]);
    log_store.flush().await.unwrap();
    let p2 = log_store.read_log_page("t-split", 0, 64).unwrap();
    assert_eq!(p2.content, "中");
    assert_eq!(p2.next_offset, 3);

    // 4. Invalid byte followed by half char ([0xFF, 0xE4], then [0xB8, 0xAD])
    log_store.register_task("t-bad-half", None);
    log_store.append_chunk("t-bad-half", &[0xFF, 0xE4]);
    log_store.flush().await.unwrap();
    let q1 = log_store.read_log_page("t-bad-half", 0, 64).unwrap();
    assert_eq!(q1.content, "\u{FFFD}");
    assert_eq!(q1.next_offset, 1);
    assert!(!q1.eof);

    log_store.append_chunk("t-bad-half", &[0xB8, 0xAD]);
    log_store.flush().await.unwrap();
    let q2 = log_store.read_log_page("t-bad-half", 1, 64).unwrap();
    assert_eq!(q2.content, "中");
    assert_eq!(q2.next_offset, 4);

    log_store.quiesce_for_delete().await;
}

#[tokio::test]
async fn bash_strips_internal_tandrio_env_vars() {
    const CHILD: &str = "TANDRIO_STRIP_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "bash::bash_strips_internal_tandrio_env_vars"])
            .env_clear()
            .env(CHILD, "1")
            .env("TANDRIO_SECRET", "top-secret-token")
            .env("KEEP_PUBLIC", "visible-value")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    for idx in 0..3 {
        let tool = fg_tool().with_backend(Arc::new(NativeCommandBackend::new()));
        let context = match idx {
            0 => ctx(dir.path()),
            1 => approved_context(&tool, ctx(dir.path())),
            _ => approved_context(&tool, ctx(dir.path()))
                .with_output_observer(Arc::new(DiscardOutput)),
        };
        let res = tool
            .run(
                &context,
                serde_json::from_value(serde_json::json!({
                    "command": "printf 'pub=%s;sec=%s' \"${KEEP_PUBLIC:-}\" \"${TANDRIO_SECRET:-}\""
                }))
                .unwrap(),
            )
            .await;
        assert!(res.ok, "case {idx}: {} / {}", res.summary, res.prompt_text);
        assert!(
            res.prompt_text.contains("pub=visible-value;sec="),
            "case {idx}: {}",
            res.prompt_text
        );
        assert!(
            !res.prompt_text.contains("top-secret-token"),
            "case {idx} leaked TANDRIO_SECRET: {}",
            res.prompt_text
        );
    }
}

#[tokio::test]
async fn foreground_bash_truncation_persists_full_log_and_read_file_recovers_all_lines() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("fg_session.jsonl");
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(&session_path, tools::TaskLogConfig::default())
            .unwrap(),
    );
    let tasks = Arc::new(TaskRegistry::new().with_log_store(Arc::clone(&store)));
    let bash = BashTool {
        registry: Arc::new(BashRegistry::new()),
        state: Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().to_path_buf(),
        ))),
        tasks: Arc::clone(&tasks),
        backend: Arc::new(NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: true,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    };
    let read_tool = tools::implementations::read_file::ReadFileTool;

    // Descriptions (both full and foreground-only) stay consistent with behavior.
    let desc_bg = bash.dynamic_description();
    assert!(desc_bg.contains("16KB (16384 bytes)"), "{desc_bg}");
    assert!(
        desc_bg.contains("when truncated and log storage is available"),
        "{desc_bg}"
    );
    assert!(desc_bg.contains("up to 64MB"), "{desc_bg}");
    assert!(desc_bg.contains("read_file"), "{desc_bg}");
    assert!(desc_bg.contains("offset/limit"), "{desc_bg}");
    let fg_only_desc = BashTool {
        registry: Arc::new(BashRegistry::new()),
        state: Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().to_path_buf(),
        ))),
        tasks: Arc::new(TaskRegistry::new()),
        backend: Arc::new(NativeCommandBackend::new()),
        background_max_runtime: DEFAULT_BACKGROUND_MAX_RUNTIME,
        pipe_drain_timeout: tools::DEFAULT_PIPE_DRAIN,
        can_background_bash: false,
        auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        defaults_seeded: std::sync::atomic::AtomicBool::new(false),
    }
    .dynamic_description();
    assert!(
        fg_only_desc.contains("16KB (16384 bytes)"),
        "{fg_only_desc}"
    );
    assert!(
        fg_only_desc.contains("when truncated and log storage is available"),
        "{fg_only_desc}"
    );
    assert!(fg_only_desc.contains("up to 64MB"), "{fg_only_desc}");
    assert!(fg_only_desc.contains("read_file"), "{fg_only_desc}");
    assert!(!fg_only_desc.contains("get_task_output"), "{fg_only_desc}");

    // 1. Small foreground command does NOT create a log file.
    let small = bash
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "printf 'small-ok\\n'".into(),
                timeout: None,
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(small.ok, "{}", small.prompt_text);
    assert!(!small.prompt_text.contains("Full output:"));
    let sidecar = tools::task_dir_for(&session_path);
    assert_eq!(std::fs::read_dir(&sidecar).unwrap().count(), 0);

    // 2. Large multiline foreground command (>32KB old capture cap) spills to disk and recovers every line via read_file.
    let large = bash
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "python3 -c 'for i in range(1, 1501): print(f\"line-{i:04}-0123456789abcdef0123456789abcdef\")'".into(),
                timeout: None,
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(large.ok, "{}", large.prompt_text);
    assert!(large.prompt_text.len() <= tools::MAX_DISPLAY_BYTES);
    assert!(large
        .prompt_text
        .contains("of 1500 (output truncated at 16KB). Full output: "));
    assert!(large
        .prompt_text
        .contains("Use read_file with offset/limit to paginate."));
    assert!(
        tasks.known_ids().is_empty(),
        "fg log must not appear in TaskRegistry"
    );
    assert!(tasks.record_snapshots().is_empty());

    let log_path = large
        .prompt_text
        .split("Full output: ")
        .nth(1)
        .and_then(|s| s.split(". Use read_file").next())
        .unwrap()
        .trim()
        .to_string();
    let full_len = std::fs::metadata(&log_path).unwrap().len();
    assert_eq!(full_len, 1500 * 43);
    assert!(full_len > 32 * 1024);

    let mut offset = 1usize;
    let mut all_pages = Vec::new();
    for _ in 0..20 {
        let recovered = read_tool
            .run(
                &ctx(dir.path()),
                serde_json::from_value(serde_json::json!({
                    "file_path": log_path,
                    "offset": offset,
                    "limit": 1000
                }))
                .unwrap(),
            )
            .await;
        assert!(recovered.ok, "{}", recovered.prompt_text);
        all_pages.push(recovered.prompt_text.clone());
        if let Some(next) = recovered
            .prompt_text
            .split("Use offset=")
            .nth(1)
            .and_then(|s| s.split(" to continue.]").next())
            .and_then(|s| s.parse::<usize>().ok())
        {
            assert!(next > offset);
            offset = next;
        } else {
            break;
        }
    }
    let joined = all_pages.join("\n");
    assert!(joined.contains("1|line-0001-"), "{joined}");
    assert!(joined.contains("750|line-0750-"), "{joined}");
    assert!(joined.contains("1500|line-1500-"), "{joined}");

    // 3. Single very long line emits single-line truncation notice and persists full line.
    let long_line = bash
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "python3 -c 'import sys; sys.stdout.write(\"L\" * 25000)'".into(),
                timeout: None,
                description: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(long_line.ok, "{}", long_line.prompt_text);
    assert!(long_line.prompt_text.len() <= tools::MAX_DISPLAY_BYTES);
    assert!(
        long_line.prompt_text.contains("of line 1 (line is "),
        "{}",
        long_line.prompt_text
    );
    assert!(long_line.prompt_text.contains("Full output: "));
    let long_path = long_line
        .prompt_text
        .split("Full output: ")
        .nth(1)
        .and_then(|s| s.split(". Use read_file").next())
        .unwrap()
        .trim();
    assert_eq!(std::fs::read_to_string(long_path).unwrap().len(), 25_000);

    // 4. Without persistent TaskLogStore, reports unavailable instead of inventing a path or glob.
    let no_store_out = run(
        "python3 -c 'for i in range(1, 601): print(f\"line-{i:04}-0123456789abcdef0123456789abcdef\")'",
        None,
    )
    .await;
    assert!(no_store_out.ok);
    assert!(no_store_out.prompt_text.len() <= tools::MAX_DISPLAY_BYTES);
    assert!(no_store_out.prompt_text.contains("Full output unavailable"));
    assert!(!no_store_out.prompt_text.contains("narrower path"));
    assert!(!no_store_out.prompt_text.contains("glob"));

    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn delayed_background_preserves_full_output_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(
            dir.path().join("delayed_background.jsonl"),
            tools::TaskLogConfig::default(),
        )
        .unwrap(),
    );
    let registry = Arc::new(BashRegistry::new());
    let tasks = Arc::new(TaskRegistry::new().with_log_store(Arc::clone(&store)));
    let cwd = dir.path().to_path_buf();
    let state = Arc::new(std::sync::Mutex::new(tools::ShellState::new(cwd.clone())));
    let tool = BashTool::new(
        Arc::clone(&registry),
        Arc::clone(&state),
        Arc::clone(&tasks),
    );
    let result = tool
        .run(
            &ctx(&cwd),
            BashArgs {
                command: "printf 'PRE_%024000d\\n' 1; while [ ! -f release ]; do sleep 0.02; done; cd /; echo POST_DONE".into(),
                timeout: Some(5000),
                description: None,
                block_until_ms: Some(100),
            },
        )
        .await;
    assert!(result.ok, "{}", result.prompt_text);
    assert!(result.prompt_text.len() <= tools::MAX_DISPLAY_BYTES);
    let id = task_id(&result.prompt_text);
    assert!(result
        .prompt_text
        .contains(&format!("task_id: {id}\nauto_wake: true\n")));
    assert!(!result.prompt_text.contains("detached:"));
    assert!(!result.prompt_text.contains("300000") && result.prompt_text.contains("timeout:0"));
    assert!(registry.active_calls().is_empty());

    // A foreground interrupt must leave the background process and its output intact.
    registry.kill();
    std::fs::write(cwd.join("release"), "").unwrap();
    let waited = tasks.wait_all(std::slice::from_ref(&id), 5000).await;
    assert_eq!(
        waited[0].1.as_ref().unwrap().status,
        tools::TaskStatus::Exited(0)
    );
    assert_eq!(state.lock().unwrap().cwd, cwd);
    store.flush().await.unwrap();
    let bg_path = store.log_path_for(&id).unwrap();
    let full = std::fs::read_to_string(&bg_path).unwrap();
    let expected = format!("PRE_{:024000}\nPOST_DONE\n", 1);
    assert_eq!(full.len(), expected.len());
    assert!(
        full == expected,
        "log must contain the full output in order"
    );
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn external_backend_without_raw_log_sink_marks_truncated_background_log_incomplete() {
    struct SnapshotOnlyHandle;
    #[async_trait::async_trait]
    impl tools::CommandHandle for SnapshotOnlyHandle {
        async fn output(
            &self,
            _: Option<tools::OutputCursor>,
        ) -> tools::BackendResult<tools::CommandOutput> {
            let mut out = tools::CommandOutput::empty(tools::OutputView::Snapshot);
            out.stdout = vec![b'a'; 16 * 1024];
            out.stdout_tail = vec![b'z'; 16 * 1024];
            out.stdout_total = 40_000;
            out.budget = 32 * 1024;
            out.truncated = true;
            Ok(out)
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
        fn request_kill(&self) {}
        async fn kill(&self) -> tools::BackendResult<()> {
            Ok(())
        }
        async fn release(&self) -> tools::BackendResult<()> {
            Ok(())
        }
    }

    struct SnapshotOnlyBackend;
    #[async_trait::async_trait]
    impl tools::CommandBackend for SnapshotOnlyBackend {
        fn readonly_env_policy(&self) -> tools::ReadonlyEnvPolicy {
            tools::ReadonlyEnvPolicy::CleanIsolated
        }
        async fn spawn(
            &self,
            _spec: tools::CommandSpec,
            _cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
            // Deliberately ignores _spec.raw_log_sink and returns a truncated snapshot.
            Ok(Arc::new(SnapshotOnlyHandle))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(
            dir.path().join("snapshot_only.jsonl"),
            tools::TaskLogConfig::default(),
        )
        .unwrap(),
    );
    let tasks = Arc::new(TaskRegistry::new().with_log_store(Arc::clone(&store)));
    let tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().to_path_buf(),
        ))),
        Arc::clone(&tasks),
    )
    .with_backend(Arc::new(SnapshotOnlyBackend));

    let started = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "echo big".into(),
                timeout: Some(5000),
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await;
    assert!(started.ok, "{}", started.prompt_text);
    let task_id = started
        .prompt_text
        .lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .expect("task_id")
        .trim()
        .to_string();

    use tools::implementations::task_output::{TaskOutputArgs, TaskOutputTool};
    let output = TaskOutputTool {
        tasks: Arc::clone(&tasks),
    }
    .run(
        &ctx(dir.path()),
        TaskOutputArgs {
            task_ids: vec![task_id],
            timeout: Some(5000),
        },
    )
    .await;
    assert!(output.ok, "{}", output.prompt_text);
    assert!(
        output
            .prompt_text
            .contains("log_availability: backend_capture_limit"),
        "{}",
        output.prompt_text
    );
    assert!(
        output
            .prompt_text
            .contains("[truncated - partial log saved (backend_capture_limit)"),
        "{}",
        output.prompt_text
    );
    assert!(
        !output.prompt_text.contains("for full content"),
        "{}",
        output.prompt_text
    );
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn block_until_ms_completing_in_foreground_spills_full_log_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tools::TaskLogStore::new_persistent(
            dir.path().join("block_fg.jsonl"),
            tools::TaskLogConfig::default(),
        )
        .unwrap(),
    );
    let tasks = Arc::new(TaskRegistry::new().with_log_store(Arc::clone(&store)));
    let tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().to_path_buf(),
        ))),
        Arc::clone(&tasks),
    );
    let out = tool
        .run(
            &ctx(dir.path()),
            BashArgs {
                command: "python3 -c 'import sys; sys.stdout.write(\"BLOCK_HEAD\\n\" + (\"x\"*90 + \"\\n\")*420 + \"BLOCK_TAIL\\n\")'".into(),
                timeout: Some(10_000),
                description: None,
                block_until_ms: Some(5_000),
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.len() <= tools::MAX_DISPLAY_BYTES);
    assert!(
        out.prompt_text.contains("Full output: "),
        "{}",
        out.prompt_text
    );
    assert!(
        !out.prompt_text.contains("Partial output"),
        "{}",
        out.prompt_text
    );
    let path_str = out
        .prompt_text
        .split("Full output: ")
        .nth(1)
        .and_then(|rest| rest.split(". Use read_file").next())
        .expect("full output path");
    let full = std::fs::read_to_string(path_str).unwrap();
    assert!(full.contains("BLOCK_HEAD"));
    assert!(full.contains("BLOCK_TAIL"));
    assert!(
        full.len() > 32 * 1024,
        "expected >32KB full log, got {}",
        full.len()
    );
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn bg_contract_detach_matrix_native() {
    check_detach_matrix(Arc::new(NativeCommandBackend::new())).await;
}

pub(super) async fn check_detach_matrix(backend: Arc<dyn tools::CommandBackend>) {
    use serde_json::json;
    use tools::{TaskEventSink, TaskLifecycleEvent, TaskLogStore, TaskOrigin};

    for block in [None, Some(0), Some(10)] {
        for detach in [None, Some(false), Some(true)] {
            let dir = tempfile::tempdir().unwrap();
            let session = dir.path().join("session.jsonl");
            let store =
                Arc::new(TaskLogStore::new_persistent(&session, Default::default()).unwrap());
            let (sink, mut events) = TaskEventSink::channel();
            let tasks = Arc::new(TaskRegistry::with_event_sink(sink).with_log_store(store.clone()));
            tasks.set_owner_session_id("owner");
            let tool = BashTool::new(
                Arc::new(BashRegistry::new()),
                Arc::new(std::sync::Mutex::new(tools::ShellState::new(
                    dir.path().to_owned(),
                ))),
                tasks.clone(),
            )
            .with_backend(backend.clone());
            let mut context = ctx(dir.path())
                .with_call_id("call")
                .with_turn_id(Some("launch".into()));
            context.task_origin = Some(tools::TaskOriginRef {
                origin_session_id: "owner".into(),
                origin_agent_path: "/root/worker".into(),
                started_turn_id: "launch".into(),
                generation: 3,
            });
            if let (Some(ms), Some(true)) = (block, detach) {
                // A NUL cannot be passed to exec, even for a valid background request.
                let invalid = json!({"command":"true\0", "block_until_ms":ms});
                let failed = tool
                    .run(&context, serde_json::from_value(invalid).unwrap())
                    .await;
                assert!(!failed.ok);
                assert!(!tasks.has_active_tasks() && tasks.undelivered_count() == 0);
                assert!(tasks.known_ids().is_empty() && events.try_recv().is_err());
            }
            let mut args = json!({"command":"true", "timeout":10000});
            if let Some(value) = detach {
                args["detach"] = json!(value);
                if let Some(ms) = block {
                    args["block_until_ms"] = json!(ms);
                }
                assert!(serde_json::from_value::<BashArgs>(args).is_err());
                assert!(tasks.known_ids().is_empty() && events.try_recv().is_err());
                store.quiesce_for_delete().await;
                continue;
            }
            if let Some(ms) = block {
                if ms > 0 {
                    args["block_until_ms"] = json!(5000);
                    let fast_foreground = tool
                        .run(&context, serde_json::from_value(args.clone()).unwrap())
                        .await;
                    let registered_ids = tasks.known_ids();
                    assert!(fast_foreground.ok && registered_ids.is_empty());
                    assert!(!fast_foreground.prompt_text.contains("auto_wake:"));
                    assert!(!tasks.has_active_tasks() && tasks.undelivered_count() == 0);
                    assert!(events.try_recv().is_err());
                }
                args["block_until_ms"] = json!(ms);
                args["command"] =
                    json!("touch ready; while [ ! -f release ]; do sleep 0.01; done; exit 7");
            }
            let result = tool
                .run(&context, serde_json::from_value(args).unwrap())
                .await;
            if block.is_none() {
                assert!(result.ok);
                assert!(tasks.known_ids().is_empty() && events.try_recv().is_err());
            } else {
                assert!(result.ok, "{}", result.prompt_text);
                let id = task_id(&result.prompt_text);
                let running = tasks.record_snapshot(&id).unwrap();
                let TaskLifecycleEvent::Started(started) = events.try_recv().unwrap() else {
                    panic!("missing start")
                };
                let recovered = TaskLogStore::recover_persisted_tasks(&session)
                    .unwrap()
                    .pop()
                    .unwrap();
                assert_eq!(running.provenance, context.task_origin);
                assert_eq!(recovered.provenance, running.provenance);
                assert_eq!(recovered.id, id);
                assert_eq!(recovered.origin, started.origin);
                assert_eq!(recovered.tool_call_id, started.tool_call_id);
                assert_eq!(recovered.owner_session_id, started.owner_session_id);
                assert_eq!(running.origin, TaskOrigin::Background);
                assert!(!running.detached);
                assert!(result
                    .prompt_text
                    .contains(&format!("task_id: {id}\nauto_wake: true\n")));
                assert!(!result.prompt_text.contains("detached:"));
                assert!(result.prompt_text.contains("suspected_stall"));
                assert!(!result.prompt_text.contains("300000"));
                assert!(result.prompt_text.contains("timeout:0 for a snapshot"));
                assert_eq!(started.id, id);
                assert_eq!(started.detached, running.detached);
                assert_eq!(started.detached, recovered.detached);
                assert_eq!(started.origin, running.origin);
                assert_eq!(started.owner_session_id.as_deref(), Some("owner"));
                assert_eq!(started.tool_call_id.as_deref(), Some("call"));
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !dir.path().join("ready").exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                std::fs::write(dir.path().join("release"), "").unwrap();
                assert_eq!(
                    tasks.wait(&id, 5000).await.unwrap().status,
                    tools::TaskStatus::Exited(7)
                );
                let terminal = tasks.record_snapshot(&id).unwrap();
                assert_eq!(terminal.detached, running.detached);
                let mut legacy = serde_json::to_value(terminal).unwrap();
                legacy["detached"] = json!(true);
                assert!(
                    serde_json::from_value::<tools::TaskRecordSnapshot>(legacy.clone())
                        .unwrap()
                        .detached
                );
                legacy.as_object_mut().unwrap().remove("detached");
                legacy.as_object_mut().unwrap().remove("origin");
                let old: tools::TaskRecordSnapshot = serde_json::from_value(legacy).unwrap();
                assert!(!old.detached && old.origin == TaskOrigin::Unknown);
            }
            store.quiesce_for_delete().await;
        }
    }
}

#[tokio::test]
async fn bg_contract_wait_evidence_late_stop() {
    use tools::implementations::kill_task::{KillTaskArgs, KillTaskTool};
    let tasks = Arc::new(TaskRegistry::new());
    let id = tasks.insert_test_task("exit 7", Default::default(), tools::TaskStatus::Running);
    tasks
        .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
        .unwrap();
    let result = KillTaskTool { tasks }
        .run(
            &ctx(Path::new(".")).with_call_id("stop"),
            KillTaskArgs {
                task_id: id.clone(),
            },
        )
        .await;
    let late_kill = &result.task_observations[0];
    assert_eq!(late_kill.exit_code, Some(7));
    assert!(result.prompt_text.contains("status: failed"));
    assert!(result.prompt_text.contains("exit_code: 7"));
    assert!(result.prompt_text.starts_with("already_exited\n"));
    assert!(
        result
            .prompt_text
            .contains(&format!("{id} termination_reason: exited (7)")),
        "{}",
        result.prompt_text
    );
}

#[tokio::test]
async fn bg_contract_wait_evidence_mixed() {
    use tools::implementations::{
        kill_task::{KillTaskArgs, KillTaskTool},
        task_output::{TaskOutputArgs, TaskOutputTool},
    };
    use tools::{TaskStatus, TerminationReason as Term, WaitReason};
    let dir = tempfile::tempdir().unwrap();
    let mut context = ctx(dir.path()).with_call_id("query");
    context.execution_owner.session_id = "query-owner".into();
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id(context.execution_owner.session_id.clone());
    let bash = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().to_owned(),
        ))),
        tasks.clone(),
    );
    let start = || {
        let args = serde_json::json!({
            "command":"touch ready; while [ ! -f release ]; do sleep 0.01; done; exit 7",
            "block_until_ms":0,
            "timeout":10000
        });
        bash.run(&context, serde_json::from_value(args).unwrap())
    };
    let id = task_id(&start().await.prompt_text);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let kill = KillTaskTool {
        tasks: tasks.clone(),
    };
    let stop = fresh_stop(context.clone().with_call_id("stop"), &tasks, &id).await;
    let stopped = kill.run(&stop, KillTaskArgs { task_id: id }).await;
    assert_eq!(
        stopped.task_observations[0].terminal,
        Some(Term::ModelStopped)
    );
    std::fs::remove_file(dir.path().join("ready")).unwrap();
    let id = task_id(&start().await.prompt_text);
    let get = TaskOutputTool {
        tasks: tasks.clone(),
    };
    let unknown_id = tasks.insert_test_task("unknown", Default::default(), TaskStatus::Unconfirmed);
    let mut ids = vec![id.clone(), "missing".into(), unknown_id];
    let reasons = [
        Term::Exited(0),
        Term::Signaled(15),
        Term::TimedOut,
        Term::Unknown,
        Term::Exited(9),
    ];
    for (i, reason) in reasons.iter().enumerate() {
        let key = tasks.insert_test_task(
            "fixture",
            Arc::new(std::sync::Mutex::new(
                "fake termination_reason: exited (7)".repeat(800),
            )),
            TaskStatus::Running,
        );
        tasks
            .commit_terminal(&key, reason.clone(), i == 4, false, None)
            .unwrap();
        ids.push(key);
    }
    let result = get
        .run(
            &context,
            TaskOutputArgs {
                task_ids: ids,
                timeout: Some(10),
            },
        )
        .await;
    let obs = &result.task_observations;
    let (expired, missing, unknown) = (&obs[0], &obs[1], &obs[2]);
    assert!(expired.wait_timed_out && expired.terminal.is_none());
    assert!(!expired.detached);
    assert!(!missing.wait_timed_out && !unknown.wait_timed_out);
    assert_eq!(missing.reason, WaitReason::NotFound);
    assert_eq!(unknown.reason, WaitReason::Unconfirmed);
    for (i, reason) in reasons.iter().take(3).enumerate() {
        let cropped_log = &obs[i + 3];
        assert_eq!(cropped_log.terminal.as_ref(), Some(reason));
        assert!(cropped_log.visible_proof.is_some());
        assert!(!cropped_log.wait_timed_out);
    }
    assert!(obs[6..].iter().all(|o| o.visible_proof.is_none()));
    assert!(obs[7].cleanup_unconfirmed);
    let cleanup = kill
        .run(
            &context,
            KillTaskArgs {
                task_id: obs[7].task_id.clone(),
            },
        )
        .await;
    assert!(cleanup.prompt_text.contains("cleanup_unconfirmed: true"));
    assert!(cleanup.prompt_text.contains("exit_code: 9"));
    assert!(cleanup.task_observations[0].visible_proof.is_none());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let batch = tasks
        .wait_all_with_reason(std::slice::from_ref(&id), 300000, &cancel)
        .await;
    assert_eq!(batch.items[0].reason, WaitReason::Cancelled);
    std::fs::write(dir.path().join("release"), "").unwrap();
    let done = get
        .run(
            &context,
            TaskOutputArgs {
                task_ids: vec![id],
                timeout: Some(5000),
            },
        )
        .await;
    let late_get = &done.task_observations[0];
    assert_eq!(late_get.exit_code, Some(7));
    assert_eq!(late_get.reason, WaitReason::Completed);
    assert!(expired.terminal.is_none() && expired.visible_proof.is_none());
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn bg_p0_clock_native_handoff() {
    for (block, at, early) in [
        (None, 30, false),
        (None, 30, true),
        (Some(0), 0, false),
        (Some(200000), 120, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = fg_tool();
        tool.state = Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().into(),
        )));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let context = ctx(dir.path()).with_output(Some(tx));
        let mut args: BashArgs =
            serde_json::from_value(serde_json::json!({"command":"sleep 300"})).unwrap();
        args.block_until_ms = block;
        if early {
            args.command = "while [ ! -f go ]; do sleep 0.01; done; echo early; sleep 300".into();
        }
        let start = tokio::time::Instant::now();
        let run = tool.run(&context, args);
        tokio::pin!(run);
        if early {
            tokio::select! { biased; _=&mut run=>panic!("early exit"), _=tokio::time::sleep(Duration::from_secs(10))=>{} }
            std::fs::write(dir.path().join("go"), "").unwrap();
            let limit = Instant::now() + Duration::from_secs(3);
            while rx.try_recv().is_err() {
                assert!(Instant::now() < limit);
                tokio::task::yield_now().await;
            }
        }
        let result = tokio::time::timeout_at(start + Duration::from_secs(at + 1), &mut run).await;
        let elapsed = start.elapsed().as_secs();
        let mut first = None;
        if result.is_ok() && at < 120 {
            first = Some(
                tool.tasks
                    .wait_all_with_reason(&tool.tasks.known_ids(), 150000, &context.cancel)
                    .await,
            );
        }
        let alert_time = start.elapsed().as_secs();
        tokio::time::resume();
        if result.is_err() {
            context.cancel.cancel();
            let _ = run.await;
        }
        tool.tasks.kill_all().await;
        let result = result.expect("missing handoff");
        assert_eq!(elapsed, at);
        assert_eq!(tool.tasks.known_ids(), [task_id(&result.prompt_text)]);
        if let Some(batch) = first {
            assert_eq!(batch.items[0].reason, tools::WaitReason::SuspectedStall);
            assert_eq!(alert_time, if early { 130 } else { 120 });
        } else {
            let idle = result
                .prompt_text
                .lines()
                .find_map(|line| line.strip_prefix("idle_ms: "))
                .unwrap_or_else(|| panic!("{}", result.prompt_text))
                .parse::<u64>()
                .unwrap();
            // Resuming the OS clock for cleanup can leave a fractional timer tick.
            assert!((120000..=120001).contains(&idle), "{}", result.prompt_text);
        }
        tokio::time::pause();
    }
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn bg_p0_clock_native_heartbeat_and_compile() {
    for heartbeat in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = fg_tool();
        tool.state = Arc::new(std::sync::Mutex::new(tools::ShellState::new(
            dir.path().into(),
        )));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let context = ctx(dir.path()).with_output(Some(tx));
        let cmd = if heartbeat {
            "for i in 1 2 3 4 5 6; do while [ ! -f beat$i ]; do sleep 0.01; done; echo same >&2; done"
        } else {
            "while [ ! -f release ]; do sleep 0.01; done"
        };
        let start = tokio::time::Instant::now();
        let result = tool
            .run(
                &context,
                serde_json::from_value(serde_json::json!({"command":cmd})).unwrap(),
            )
            .await;
        let ids = tool.tasks.known_ids();
        assert_eq!(start.elapsed().as_secs(), 30, "{}", result.prompt_text);
        assert_eq!(ids.len(), 1);
        if heartbeat {
            for i in 1..=6 {
                tokio::time::sleep_until(start + Duration::from_secs(60 * i)).await;
                std::fs::write(dir.path().join(format!("beat{i}")), "").unwrap();
                let limit = Instant::now() + Duration::from_secs(3);
                while rx.try_recv().is_err() {
                    assert!(Instant::now() < limit);
                    tokio::task::yield_now().await;
                }
                let poll = tool
                    .tasks
                    .wait_all_with_reason(&ids, 0, &context.cancel)
                    .await;
                if let Some(p) = poll.items[0].progress {
                    assert_eq!((p.stall_count, p.output_bytes), (0, 5 * i));
                }
            }
        } else {
            let alert = tool
                .tasks
                .wait_all_with_reason(&ids, 150000, &context.cancel)
                .await;
            assert_eq!(alert.items[0].reason, tools::WaitReason::SuspectedStall);
            assert_eq!(start.elapsed().as_secs(), 120);
        }
        let wait = tool
            .tasks
            .wait_all_with_reason(&ids, 60000, &context.cancel);
        tokio::pin!(wait);
        if !heartbeat {
            tokio::select! { biased; _=&mut wait=>panic!("repeated alert"), _=tokio::time::sleep(Duration::from_secs(45))=>{} }
            std::fs::write(dir.path().join("release"), "").unwrap();
        }
        // Let the OS reap and drain without auto-advancing the paused clock.
        let elapsed = start.elapsed().as_secs();
        tokio::time::resume();
        let done = wait.await;
        assert_eq!(elapsed, if heartbeat { 360 } else { 165 });
        assert_eq!(done.items[0].reason, tools::WaitReason::Completed);
        assert_eq!(
            done.items[0].snapshot.as_ref().unwrap().status,
            tools::TaskStatus::Exited(0)
        );
        tokio::time::pause();
    }
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn bg_p0_clock_delayed_native_handle_preserves_start() {
    struct DelayedNative;
    #[async_trait::async_trait]
    impl tools::CommandBackend for DelayedNative {
        async fn spawn(
            &self,
            spec: tools::CommandSpec,
            cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
            let handle =
                tools::CommandBackend::spawn(&NativeCommandBackend::new(), spec, cancel).await?;
            tokio::time::sleep(Duration::from_secs(20)).await;
            Ok(handle)
        }
    }
    let tool = fg_tool().with_backend(Arc::new(DelayedNative));
    let context = ctx(&std::env::temp_dir());
    let start = tokio::time::Instant::now();
    let result = tool
        .run(
            &context,
            serde_json::from_value(serde_json::json!({"command":"sleep 300"})).unwrap(),
        )
        .await;
    let handoff = start.elapsed();
    let batch = tool
        .tasks
        .wait_all_with_reason(&tool.tasks.known_ids(), 150000, &context.cancel)
        .await;
    let alert = start.elapsed();
    tokio::time::resume();
    tool.tasks.kill_all().await;
    assert!(result.ok, "{}", result.prompt_text);
    assert_eq!(handoff.as_secs(), 30);
    assert_eq!(batch.items[0].reason, tools::WaitReason::SuspectedStall);
    assert_eq!(alert.as_secs(), 120);
}
