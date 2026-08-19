use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use nanobuild_tools::implementations::bash::{clamp_timeout, BashArgs, BashTool};
use nanobuild_tools::{BashRegistry, TaskRegistry, Tool, ToolBridge, ToolContext, ToolRunResult};

fn ctx(cwd: &Path) -> ToolContext {
    ToolContext {
        cwd: cwd.to_path_buf(),
        cancel: CancellationToken::new(),
        output: None,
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
        state: Arc::new(std::sync::Mutex::new(nanobuild_tools::ShellState::new(
            cwd.clone(),
        ))),
        tasks: Arc::new(TaskRegistry::new()),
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
    });
    let bridge = Arc::new(bridge);

    let cancel = CancellationToken::new();
    let ctx = ToolContext {
        cwd: std::env::temp_dir(),
        cancel: cancel.clone(),
        output: None,
    };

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
    let state = Arc::new(std::sync::Mutex::new(nanobuild_tools::ShellState::new(
        dir.path().to_path_buf(),
    )));
    let tool = BashTool {
        registry,
        state: state.clone(),
        tasks: Arc::new(TaskRegistry::new()),
    };
    let ctx = ToolContext {
        cwd: dir.path().to_path_buf(),
        cancel: CancellationToken::new(),
        output: None,
    };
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
    let mut state = nanobuild_tools::ShellState::new(std::env::temp_dir());
    let dump = format!(
        "{}\nexport FOO='ok'\nexport NANOBUILD_SHELL_STATE='/tmp/x'\nexport SHLVL='2'\n",
        std::env::temp_dir().display()
    );
    assert!(state.apply_dump(&dump));
    assert!(state.exports.contains("FOO="));
    assert!(!state.exports.contains("NANOBUILD_SHELL_STATE"));
    assert!(!state.exports.contains("SHLVL="));
}

#[cfg(unix)]
#[test]
fn private_state_file_is_mode_0600_and_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;

    let file = nanobuild_tools::private_state_file().unwrap();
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
            ToolContext {
                cwd: dir.path().to_path_buf(),
                cancel: CancellationToken::new(),
                output: None,
            },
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
async fn await_bash_snapshot_and_unknown() {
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
            "await_bash",
            serde_json::json!({"task_id": id, "timeout": 0}),
            "w",
        )
        .await;
    assert!(snap.ok);
    assert!(snap.prompt_text.contains("running"));
    let missing = bridge
        .call(
            ctx(dir.path()),
            "await_bash",
            serde_json::json!({"task_id":"b-nope"}),
            "w2",
        )
        .await;
    assert!(!missing.ok);
    assert!(missing.prompt_text.contains("unknown task"));
    bridge.kill_all_background().await;
}

#[tokio::test]
async fn await_bash_sees_output_while_background_task_still_running() {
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
                "await_bash",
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
            "await_bash",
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
            "await_bash",
            serde_json::json!({"task_id":id,"timeout":2_000}),
            "w-block-deadline",
        )
        .await;
    assert!(done.prompt_text.contains("killed") || done.prompt_text.contains("signal"));
}
