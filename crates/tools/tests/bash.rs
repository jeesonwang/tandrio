use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use tools::implementations::bash::{clamp_timeout, BashArgs, BashTool};
use tools::{
    BashRegistry, NativeCommandBackend, TaskRegistry, Tool, ToolBridge, ToolContext,
    ToolDisplayData, ToolDisplayStatus, ToolRunResult,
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
    };
    tool.run(
        &ctx(&cwd),
        BashArgs {
            command: command.to_string(),
            timeout,
            description: None,
            background: None,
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
async fn truncates_large_output_head_and_tail() {
    let out = run("python3 -c 'print(\"x\"*80000)'", None).await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("truncated"));
    assert!(out.prompt_text.len() < 40_000);
}

#[tokio::test]
async fn drains_stdout_and_stderr_concurrently_without_pipe_deadlock() {
    let command = r#"
( printf 'STDOUT_HEAD'; dd if=/dev/zero bs=1024 count=256 2>/dev/null | tr '\0' 'x'; printf 'STDOUT_TAIL' ) &
( printf 'STDERR_HEAD'; dd if=/dev/zero bs=1024 count=256 2>/dev/null | tr '\0' 'y'; printf 'STDERR_TAIL' ) >&2 &
wait
"#;
    let start = Instant::now();
    let out = tokio::time::timeout(Duration::from_secs(3), run(command, Some(10_000)))
        .await
        .expect("stdout/stderr drain deadlocked");
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(
        out.prompt_text.contains("STDOUT_HEAD"),
        "{}",
        out.prompt_text
    );
    assert!(
        out.prompt_text.contains("STDOUT_TAIL"),
        "{}",
        out.prompt_text
    );
    assert!(
        out.prompt_text.contains("STDERR_HEAD"),
        "{}",
        out.prompt_text
    );
    assert!(
        out.prompt_text.contains("STDERR_TAIL"),
        "{}",
        out.prompt_text
    );
    assert!(out.prompt_text.contains("truncated"), "{}", out.prompt_text);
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
fn args_accept_string_timeout_like_grok_models() {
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
    };
    let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
    let first = tool
        .run(
            &ctx,
            BashArgs {
                command: format!("cd '{}' && export FOO=bar", nested.display()),
                timeout: Some(5_000),
                description: None,
                background: None,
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
                background: None,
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
fn apply_dump_drops_internal_nanobuild_vars() {
    let mut state = tools::ShellState::new(std::env::temp_dir());
    let dump = format!(
        "{}\0FOO=ok\nnext\0NANOBUILD_SHELL_STATE=line1\nline2\0SHLVL=2\0",
        std::env::temp_dir().display()
    );
    assert!(state.apply_dump(dump.as_bytes()));
    assert!(state.exports.contains("FOO="));
    assert!(state.exports.contains("ok\nnext"));
    assert!(!state.exports.contains("NANOBUILD_SHELL_STATE"));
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
                "command": "export NANOBUILD_MULTILINE='line1\nline2'; export KEEP='ok\nnext'"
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
            serde_json::json!({"command": "sleep 30", "background": true}),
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
            serde_json::json!({"command": "sleep 30", "background": true}),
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
            serde_json::json!({"command":"sleep 30","background":true}),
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
                "background": true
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
            serde_json::json!({"command":"sleep 30","background":true,"timeout":200}),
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
                background: None,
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
                background: None,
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
                background: None,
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
                background: None,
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
                background: None,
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
                "background": true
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
                "background": true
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

#[tokio::test]
async fn kill_task_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let out = bridge
        .call(
            ctx(dir.path()),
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
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "printf '%s\\n' \"$$\" > bg.pid; sleep 30",
                "background": true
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
            ctx(dir.path()),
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
            ctx(dir.path()),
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
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command": "true", "background": true}),
            "c-done",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let done = bridge
        .call(
            ctx(dir.path()),
            "get_task_output",
            serde_json::json!({"task_id": id, "timeout": 2_000}),
            "w-done",
        )
        .await;
    assert!(done.prompt_text.contains("exit: 0"), "{}", done.prompt_text);

    let out = bridge
        .call(
            ctx(dir.path()),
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
    let bridge = live_bridge(dir.path());
    let first = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "printf '%s\\n' \"$$\" > first.pid; sleep 30",
                "background": true
            }),
            "c-first",
        )
        .await;
    let second = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "printf '%s\\n' \"$$\" > second.pid; sleep 30",
                "background": true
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
            ctx(dir.path()),
            "kill_task",
            serde_json::json!({"task_id": first_id}),
            "k-first",
        )
        .await;
    assert!(killed.ok, "{}", killed.prompt_text);

    assert_eq!(unsafe { libc::kill(second_pid, 0) }, 0);
    let snap = bridge
        .call(
            ctx(dir.path()),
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
    let bridge = std::sync::Arc::new(live_bridge(dir.path()));
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command": "sleep 30", "background": true}),
            "c-wait",
        )
        .await;
    let id = task_id(&started.prompt_text);
    let waiting = {
        let bridge = std::sync::Arc::clone(&bridge);
        let cwd = dir.path().to_path_buf();
        let id = id.clone();
        tokio::spawn(async move {
            bridge
                .call(
                    ToolContext::new(cwd, CancellationToken::new()),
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
            ctx(dir.path()),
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
    let bridge = std::sync::Arc::new(live_bridge(dir.path()));
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({
                "command": "trap '' TERM; printf '%s\\n' \"$$\" > bg.pid; while true; do sleep 1; done",
                "background": true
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
        let cwd = dir.path().to_path_buf();
        let id = id.clone();
        tokio::spawn(async move {
            bridge
                .call(
                    ToolContext::new(cwd, CancellationToken::new()),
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
        let cwd = dir.path().to_path_buf();
        let id = id.clone();
        tokio::spawn(async move {
            bridge
                .call(
                    ToolContext::new(cwd, CancellationToken::new()),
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
async fn get_task_output_accepts_grok_build_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = live_bridge(dir.path());
    let started = bridge
        .call(
            ctx(dir.path()),
            "bash",
            serde_json::json!({"command": "sleep 30", "background": true}),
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
                "background": true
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
                "background": true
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
    use std::sync::{Arc, Mutex, OnceLock};

    use super::*;

    struct BgSession {
        dir: tempfile::TempDir,
        bridge: ToolBridge,
    }

    fn bg_slot() -> &'static Mutex<Option<Arc<BgSession>>> {
        static SLOT: OnceLock<Mutex<Option<Arc<BgSession>>>> = OnceLock::new();
        SLOT.get_or_init(|| Mutex::new(None))
    }

    fn current_session() -> Arc<BgSession> {
        bg_slot()
            .lock()
            .expect("task display session")
            .clone()
            .expect("run_background first")
    }

    async fn run_background(command: &str) -> ToolRunResult {
        let dir = tempfile::tempdir().unwrap();
        let bridge = live_bridge(dir.path());
        let session = Arc::new(BgSession { dir, bridge });
        *bg_slot().lock().expect("task display session") = Some(Arc::clone(&session));
        session
            .bridge
            .call(
                ctx(session.dir.path()),
                "bash",
                serde_json::json!({"command": command, "background": true}),
                "c-task-display",
            )
            .await
    }

    fn display_task_id(started: &ToolRunResult) -> String {
        if let Some(ToolDisplayData::Execute(display)) = &started.display {
            if let Some(id) = &display.task_id {
                return id.clone();
            }
        }
        task_id(&started.prompt_text)
    }

    async fn get_task_output(id: &str) -> ToolRunResult {
        let session = current_session();
        let out = session
            .bridge
            .call(
                ctx(session.dir.path()),
                "get_task_output",
                serde_json::json!({"task_ids": [id], "timeout": 2_000}),
                "w-task-display",
            )
            .await;
        session.bridge.kill_all_background().await;
        out
    }

    async fn kill_display_status(id: &str) -> ToolDisplayStatus {
        let dir = tempfile::tempdir().unwrap();
        let bridge = live_bridge(dir.path());
        let out = bridge
            .call(
                ctx(dir.path()),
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
        let started = run_background("printf '10%%\\r20%%\\n'").await;
        let id = display_task_id(&started);
        let polled = get_task_output(&id).await;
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
        let bridge = live_bridge(dir.path());
        let started = bridge
            .call(
                ctx(dir.path()),
                "bash",
                serde_json::json!({"command": "sleep 30", "background": true}),
                "c-kill-display",
            )
            .await;
        let id = display_task_id(&started);
        let killed = bridge
            .call(
                ctx(dir.path()),
                "kill_task",
                serde_json::json!({"task_id": id}),
                "k-kill-display",
            )
            .await;
        let ToolDisplayData::Task(display) = killed.display.expect("task display") else {
            panic!("expected task display");
        };
        assert_eq!(display.tasks[0].status, ToolDisplayStatus::Killed);
        assert!(killed.prompt_text.starts_with("killed\n"));

        let started = bridge
            .call(
                ctx(dir.path()),
                "bash",
                serde_json::json!({"command": "true", "background": true}),
                "c-exited-display",
            )
            .await;
        let id = display_task_id(&started);
        let done = bridge
            .call(
                ctx(dir.path()),
                "get_task_output",
                serde_json::json!({"task_id": id, "timeout": 2_000}),
                "w-exited-display",
            )
            .await;
        assert!(done.prompt_text.contains("exit: 0"), "{}", done.prompt_text);
        let already = bridge
            .call(
                ctx(dir.path()),
                "kill_task",
                serde_json::json!({"task_id": id}),
                "k-exited-display",
            )
            .await;
        let ToolDisplayData::Task(display) = already.display.expect("task display") else {
            panic!("expected task display");
        };
        assert_eq!(display.tasks[0].status, ToolDisplayStatus::AlreadyExited);
        assert!(already.prompt_text.starts_with("already_exited\n"));
    }
}
