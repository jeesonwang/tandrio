use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nanobuild_mcp::{
    config_fingerprint, render_result, McpClient, McpError, McpServerConfig, ResolvedSecrets,
};
use nanobuild_tools::{RegistrationAccess, ToolContext, ToolOrigin};
use tokio_util::sync::CancellationToken;

static REAP_MARKER_SEQ: AtomicU64 = AtomicU64::new(0);

fn server_bin() -> PathBuf {
    nanobuild_mcp::fixture_server_bin()
}

fn fault_bin() -> PathBuf {
    nanobuild_mcp::fixture_fault_bin()
}

fn stdio_config(name: &str, bin: PathBuf) -> McpServerConfig {
    let mut config = McpServerConfig::stdio(name, bin.to_string_lossy().into_owned());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
}

async fn connect(config: McpServerConfig) -> Result<std::sync::Arc<McpClient>, McpError> {
    McpClient::connect(config, std::env::temp_dir(), CancellationToken::new()).await
}

fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn unique_reap_marker() -> String {
    format!(
        "mcp-reap-{}-{}",
        std::process::id(),
        REAP_MARKER_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn pids_matching(marker: &str) -> Vec<u32> {
    let output = std::process::Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let (pid, command) = line.split_once(char::is_whitespace)?;
            if command.contains(marker) {
                pid.trim().parse().ok()
            } else {
                None
            }
        })
        .collect()
}

fn spawn_pid_sampler(marker: String) -> tokio::task::JoinHandle<Option<u32>> {
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(pid) = pids_matching(&marker).into_iter().next() {
                return Some(pid);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
}

async fn connect_expect_err_reaped(mut config: McpServerConfig) -> McpError {
    let marker = unique_reap_marker();
    config.args.push(marker.clone());
    let sampler = spawn_pid_sampler(marker);
    let err = connect(config).await.expect_err("connect should fail");
    let pid = sampler
        .await
        .expect("sampler join")
        .expect("child pid observed");
    assert!(
        !process_alive(pid),
        "child {pid} should be reaped (no zombie)"
    );
    err
}

#[tokio::test]
async fn initialize_lists_pages_and_calls_tools() {
    let client = connect(stdio_config("fixture", server_bin()))
        .await
        .expect("connect fixture server");
    let tools = client.registrations().expect("registrations");
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool.tool.id().to_string())
        .collect();
    assert_eq!(names, vec!["fixture__echo", "fixture__fail"]);
    assert!(tools
        .iter()
        .all(|tool| matches!(tool.access, RegistrationAccess::Mcp)));

    let echo = client
        .call(
            "echo",
            serde_json::json!({"q": "hi"}),
            CancellationToken::new(),
        )
        .await
        .expect("echo");
    assert_ne!(echo.is_error, Some(true));
    let echo_text = echo
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
        .collect::<String>();
    assert!(echo_text.contains("hi"));
    assert!(!echo_text.contains("__"));

    let fail = client
        .call("fail", serde_json::json!({}), CancellationToken::new())
        .await
        .expect("fail");
    assert_eq!(fail.is_error, Some(true));
    let rendered = render_result(fail);
    assert!(!rendered.ok);

    let echo_tool = &tools[0];
    let spec = echo_tool.tool.definition();
    assert_eq!(spec.name, "fixture__echo");
    assert_eq!(spec.parameters["type"], "object");
    let ctx = ToolContext::new(PathBuf::from("."), CancellationToken::new());
    let result = echo_tool
        .tool
        .call(ctx, serde_json::json!({"via": "adapter"}))
        .await;
    assert!(result.ok);
    assert!(result.prompt_text.contains("via"));

    let pid = client.child_pid();
    let started = Instant::now();
    client.shutdown().await.expect("shutdown");
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "shutdown must close stdin before the 2s grace wait, took {:?}",
        started.elapsed()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!process_alive(pid), "child {pid} should be reaped");
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_kills_process_group_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("sleep.pid");
    let mut config = stdio_config("docs", server_bin());
    config.env.insert(
        "SPAWN_SLEEP_PID_FILE".into(),
        pid_file.to_string_lossy().into_owned(),
    );
    let client = connect(config)
        .await
        .expect("connect fixture that spawned a sleep child");
    let deadline = Instant::now() + Duration::from_secs(5);
    let grandchild = loop {
        if let Ok(body) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = body.trim().parse::<u32>() {
                break pid;
            }
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for spawned sleep pid");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        process_alive(grandchild),
        "grandchild {grandchild} should still be running before shutdown"
    );
    client.shutdown().await.expect("shutdown");
    let deadline = Instant::now() + Duration::from_secs(2);
    while process_alive(grandchild) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_alive(grandchild),
        "grandchild {grandchild} must die with the process group on a graceful shutdown"
    );
}

#[tokio::test]
async fn non_object_call_arguments_are_rejected_without_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls.log");
    let mut config = stdio_config("docs", server_bin());
    config
        .env
        .insert("CALL_LOG".into(), log.to_string_lossy().into_owned());
    let client = connect(config).await.expect("connect");
    let err = client
        .call("echo", serde_json::json!([1, 2]), CancellationToken::new())
        .await
        .expect_err("non-object arguments");
    assert!(matches!(err, McpError::InvalidCatalog(_)), "{err:?}");
    let body = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !body.lines().any(|line| line == "echo"),
        "must not send tools/call: {body}"
    );
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn hanging_list_times_out_as_timeout_not_transport() {
    let mut config = stdio_config("docs", server_bin());
    config.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    config.startup_timeout_sec = 1;
    let err = connect(config).await.expect_err("hung list");
    assert!(
        matches!(err, McpError::Timeout),
        "tools/list timeout must be Timeout, got {err:?}"
    );
}

#[tokio::test]
async fn hang_call_can_be_cancelled() {
    let mut config = stdio_config("hang", server_bin());
    config.env.insert("FIXTURE_MODE".into(), "hang".into());
    let client = connect(config).await.expect("connect hang fixture");
    let cancel = CancellationToken::new();
    let call = {
        let client = std::sync::Arc::clone(&client);
        let cancel = cancel.clone();
        tokio::spawn(async move { client.call("echo", serde_json::json!({}), cancel).await })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    let pid = client.child_pid();
    let err = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .expect("call should finish after cancel")
        .expect("join");
    assert!(matches!(err, Err(McpError::Cancelled)));
    client.shutdown().await.expect("shutdown");
    assert!(
        !process_alive(pid),
        "child {pid} should be reaped (no zombie)"
    );
}

#[tokio::test]
async fn hang_call_sends_cancelled_notification_to_server() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls.log");
    let mut config = stdio_config("hang", server_bin());
    config.env.insert("FIXTURE_MODE".into(), "hang".into());
    config
        .env
        .insert("CALL_LOG".into(), log.to_string_lossy().into_owned());
    let client = connect(config).await.expect("connect hang fixture");
    let cancel = CancellationToken::new();
    let call = {
        let client = std::sync::Arc::clone(&client);
        let cancel = cancel.clone();
        tokio::spawn(async move { client.call("echo", serde_json::json!({}), cancel).await })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if log.exists() && std::fs::read_to_string(&log).unwrap().contains("echo") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for tools/call");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .expect("call should finish after cancel")
        .expect("join");
    assert!(matches!(err, Err(McpError::Cancelled)));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let body = std::fs::read_to_string(&log).unwrap_or_default();
        if body.lines().any(|line| line == "cancelled") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("server must receive notifications/cancelled, log={body}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn list_changed_increments_watch() {
    let mut config = stdio_config("changed", server_bin());
    config
        .env
        .insert("FIXTURE_MODE".into(), "list_changed".into());
    let client = connect(config).await.expect("connect list_changed");
    let mut rx = client.list_changed();
    if *rx.borrow() == 0 {
        tokio::time::timeout(Duration::from_secs(2), rx.changed())
            .await
            .expect("list_changed notification")
            .expect("watch");
    }
    assert!(*rx.borrow() >= 1);
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn repeated_cursor_fails_without_partial_catalog() {
    let mut config = stdio_config("repeat", server_bin());
    config
        .env
        .insert("FIXTURE_MODE".into(), "repeat_cursor".into());
    let err = connect(config).await.expect_err("repeat cursor");
    assert!(matches!(err, McpError::CatalogLimit(_)), "{err:?}");
}

#[tokio::test]
async fn oversized_fails_before_decode() {
    let mut config = stdio_config("oversize", fault_bin());
    config.env.insert("FIXTURE_MODE".into(), "oversized".into());
    config.startup_timeout_sec = 3;
    let err = connect_expect_err_reaped(config).await;
    assert!(matches!(err, McpError::CatalogLimit(_)), "{err:?}");
}

#[tokio::test]
async fn invalid_json_is_transport_or_timeout() {
    let mut config = stdio_config("badjson", fault_bin());
    config
        .env
        .insert("FIXTURE_MODE".into(), "invalid_json".into());
    config.startup_timeout_sec = 2;
    let err = connect_expect_err_reaped(config).await;
    assert!(
        matches!(err, McpError::Transport(_) | McpError::Timeout),
        "{err:?}"
    );
}

#[tokio::test]
async fn stderr_flood_does_not_deadlock() {
    let mut config = stdio_config("err", fault_bin());
    config.env.insert("FIXTURE_MODE".into(), "stderr".into());
    config.startup_timeout_sec = 1;
    let connect = tokio::time::timeout(Duration::from_secs(10), connect_expect_err_reaped(config));
    let err = connect.await.expect("stderr connect should not hang");
    assert!(
        matches!(err, McpError::Timeout | McpError::Transport(_)),
        "{err:?}"
    );
}

#[test]
fn fingerprint_is_stable_and_secret_sensitive() {
    let mut config = McpServerConfig::stdio("docs", "mcp-docs");
    config.env.insert("MODE".into(), "readonly".into());
    let mut resolved = ResolvedSecrets {
        env_vars_resolved: BTreeMap::from([("DOCS_TOKEN".into(), "super-secret-token".into())]),
        bearer_value: None,
    };
    let first = config_fingerprint(&config, &resolved);
    let second = config_fingerprint(&config, &resolved);
    assert_eq!(first, second);

    resolved
        .env_vars_resolved
        .insert("DOCS_TOKEN".into(), "rotated".into());
    assert_ne!(first, config_fingerprint(&config, &resolved));

    let mut http = config.clone();
    http.command = None;
    http.url = Some("https://mcp.example.test/mcp".into());
    assert_ne!(first, config_fingerprint(&http, &resolved));
}

#[tokio::test]
async fn registrations_include_fingerprint_but_debug_omits_secrets() {
    let mut config = stdio_config("docs", server_bin());
    config.env.insert("VISIBLE".into(), "no-secret".into());
    let resolved = ResolvedSecrets::default();
    let expected = config_fingerprint(&config, &resolved);
    let client = connect(config).await.expect("connect");
    let tools = client.registrations().expect("registrations");
    let origin = &tools[0].origin;
    match origin {
        ToolOrigin::Mcp {
            server,
            tool,
            config_fingerprint,
        } => {
            assert_eq!(server, "docs");
            assert_eq!(tool, "echo");
            assert_eq!(config_fingerprint, &expected);
        }
        other => panic!("expected MCP origin, got {other:?}"),
    }
    let origin_debug = format!("{origin:?}");
    let client_debug = format!("{client:?}");
    let summary = client.status_summary();
    assert!(origin_debug.contains("docs"));
    assert!(!origin_debug.contains(&expected));
    assert!(!client_debug.contains(&expected));
    assert!(!client_debug.contains("super-secret-token"));
    assert!(!summary.contains(&expected));
    client.shutdown().await.expect("shutdown");
}
