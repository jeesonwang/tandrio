use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use nanobuild_tools::implementations::bash::{clamp_timeout, BashArgs, BashTool};
use nanobuild_tools::{BashRegistry, Tool, ToolBridge, ToolContext, ToolRunResult};

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir(),
        cancel: CancellationToken::new(),
        output: None,
    }
}

async fn run(command: &str, timeout: Option<u64>) -> ToolRunResult {
    let cwd = std::env::temp_dir();
    let tool = BashTool {
        registry: Arc::new(BashRegistry::new()),
        state: Arc::new(std::sync::Mutex::new(nanobuild_tools::ShellState::new(
            cwd,
        ))),
    };
    tool.run(
        &ctx(),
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
    bridge.register(BashTool { registry, state });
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
    let state = Arc::new(std::sync::Mutex::new(
        nanobuild_tools::ShellState::new(dir.path().to_path_buf()),
    ));
    let tool = BashTool {
        registry,
        state: state.clone(),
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
