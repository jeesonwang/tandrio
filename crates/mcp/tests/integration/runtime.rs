use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mcp::{
    fixture_fault_bin, fixture_server_bin, McpRuntime, McpServerConfig, McpServerRole,
    McpServerStatus,
};
use tokio_util::sync::CancellationToken;
use tools::{ToolBridge, ToolContext};

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn stdio(name: &str, bin: PathBuf) -> McpServerConfig {
    let mut config = McpServerConfig::stdio(name, bin.to_string_lossy().into_owned());
    config.startup_timeout_sec = 5;
    config.tool_timeout_sec = 5;
    config
}

fn healthy(name: &str) -> McpServerConfig {
    stdio(name, fixture_server_bin())
}

fn hang_list(name: &str) -> McpServerConfig {
    let mut config = stdio(name, fixture_server_bin());
    config.env.insert("FIXTURE_MODE".into(), "hang_list".into());
    config.startup_timeout_sec = 60;
    config
}

fn list_changed(name: &str) -> McpServerConfig {
    let mut config = healthy(name);
    config
        .env
        .insert("FIXTURE_MODE".into(), "list_changed".into());
    config
}

fn fail_refresh(name: &str) -> McpServerConfig {
    let mut config = healthy(name);
    config
        .env
        .insert("FIXTURE_MODE".into(), "fail_refresh".into());
    config
}

fn notify_during_refresh(name: &str) -> McpServerConfig {
    let mut config = healthy(name);
    config
        .env
        .insert("FIXTURE_MODE".into(), "notify_during_refresh".into());
    config
}

fn bulk(name: &str, count: usize) -> McpServerConfig {
    let mut config = healthy(name);
    config.env.insert("FIXTURE_MODE".into(), "bulk".into());
    config.env.insert("TOOL_COUNT".into(), count.to_string());
    config
}

fn hang_refresh(name: &str) -> McpServerConfig {
    let mut config = healthy(name);
    config
        .env
        .insert("FIXTURE_MODE".into(), "hang_refresh".into());
    config
}

fn grow_on_refresh(name: &str, count: usize) -> McpServerConfig {
    let mut config = healthy(name);
    config
        .env
        .insert("FIXTURE_MODE".into(), "grow_on_refresh".into());
    config.env.insert("TOOL_COUNT".into(), count.to_string());
    config
}

fn skip_invalid(name: &str) -> McpServerConfig {
    let mut config = healthy(name);
    config
        .env
        .insert("FIXTURE_MODE".into(), "skip_invalid".into());
    config
}

fn hang_call(name: &str, log: &std::path::Path) -> McpServerConfig {
    let mut config = healthy(name);
    config.env.insert("FIXTURE_MODE".into(), "hang".into());
    config
        .env
        .insert("CALL_LOG".into(), log.to_string_lossy().into_owned());
    config
}

fn map(configs: impl IntoIterator<Item = McpServerConfig>) -> BTreeMap<String, McpServerConfig> {
    configs
        .into_iter()
        .map(|config| (config.name.clone(), config))
        .collect()
}

async fn wait_until(pred: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !pred() {
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for runtime condition");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn tool_names(runtime: &McpRuntime) -> Vec<String> {
    runtime
        .snapshot()
        .registrations
        .into_iter()
        .map(|tool| tool.tool.id().to_string())
        .collect()
}

#[tokio::test]
async fn empty_initialize_does_not_spawn_processes() {
    let runtime = McpRuntime::new(BTreeMap::new(), std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("empty initialize");
    let snap = runtime.snapshot();
    assert_eq!(snap.generation, 0);
    assert!(snap.statuses.is_empty());
    assert!(snap.registrations.is_empty());
    assert!(runtime.child_pids().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn reinitialize_invalidates_published_tools_on_failure_or_cancellation() {
    for cancelled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::os::unix::fs::symlink(fixture_server_bin(), &bin).unwrap();
        let runtime = McpRuntime::new(map([stdio("docs", bin.clone())]), dir.path().into());
        runtime.initialize(CancellationToken::new()).await.unwrap();
        let bridge = ToolBridge::new();
        let before = runtime.snapshot();
        bridge
            .replace_mcp_tools(before.generation, before.registrations)
            .unwrap();
        assert!(bridge.snapshot().contains("docs__echo"));
        std::fs::remove_file(bin).unwrap();
        let cancel = CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        let result = runtime.initialize(cancel).await;
        if cancelled {
            assert!(matches!(result, Err(mcp::McpError::Cancelled)));
        } else {
            result.unwrap();
            assert_eq!(runtime.snapshot().statuses["docs"], McpServerStatus::Failed);
        }
        let after = runtime.snapshot();
        assert!(after.generation > before.generation);
        bridge
            .replace_mcp_tools(after.generation, after.registrations)
            .unwrap();
        assert!(!bridge.snapshot().contains("docs__echo"));
        runtime.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reinitialize_bounds_retirement_and_shutdown_reaps_all_stopped_servers() {
    for cancelled in [true, false] {
        let runtime = McpRuntime::with_startup_limits(
            map((0..4).map(|i| healthy(&format!("server{i}")))),
            std::env::temp_dir(),
            4,
            Duration::from_secs(1),
        );
        runtime.initialize(CancellationToken::new()).await.unwrap();
        let pids = runtime.child_pids();
        assert_eq!(pids.len(), 4);
        for pid in &pids {
            assert!(std::process::Command::new("kill")
                .args(["-STOP", &pid.to_string()])
                .status()
                .unwrap()
                .success());
        }
        let cancel = CancellationToken::new();
        let mut init = Box::pin(runtime.initialize(cancel.clone()));
        assert!(futures::poll!(&mut init).is_pending());
        if cancelled {
            cancel.cancel();
        }
        let budget = if cancelled { 500 } else { 1600 };
        let result = tokio::time::timeout(Duration::from_millis(budget), init)
            .await
            .expect("old servers exceeded the startup/cancel budget");
        if cancelled {
            assert!(matches!(result, Err(mcp::McpError::Cancelled)));
            // An immediate retry must join the same retirement, never launch
            // another copy alongside the stopped server.
            let retry = runtime.reconnect("server0", CancellationToken::new());
            assert!(tokio::time::timeout(Duration::from_millis(200), retry)
                .await
                .is_err());
            assert!(runtime.child_pids().is_empty());
        } else {
            result.unwrap();
            assert!(runtime
                .snapshot()
                .statuses
                .values()
                .all(|s| *s == McpServerStatus::Failed));
        }
        tokio::time::timeout(Duration::from_secs(5), runtime.shutdown())
            .await
            .unwrap()
            .unwrap();
        for pid in pids {
            assert!(!process_alive(pid), "retired child {pid} is still alive");
        }
    }
}

#[tokio::test]
async fn healthy_and_hang_respect_global_deadline() {
    let runtime = McpRuntime::with_startup_limits(
        map([healthy("ok"), hang_list("stuck")]),
        std::env::temp_dir(),
        4,
        Duration::from_secs(2),
    );
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("mixed initialize returns after deadline");
    let snap = runtime.snapshot();
    assert_eq!(
        snap.statuses.get("ok"),
        Some(&McpServerStatus::Ready),
        "statuses={:?}",
        snap.statuses
    );
    assert_eq!(
        snap.statuses.get("stuck"),
        Some(&McpServerStatus::Failed),
        "statuses={:?} last_errors={:?}",
        snap.statuses,
        snap.last_errors
    );
    assert!(tool_names(&runtime).iter().any(|name| name == "ok__echo"));
    assert!(!tool_names(&runtime)
        .iter()
        .any(|name| name.starts_with("stuck__")));

    let echo = snap
        .registrations
        .iter()
        .find(|tool| tool.tool.id() == "ok__echo")
        .expect("ok echo");
    let result = echo
        .tool
        .call(
            ToolContext::new(PathBuf::from("."), CancellationToken::new()),
            serde_json::json!({"q": "hi"}),
        )
        .await;
    assert!(result.ok, "{}", result.prompt_text);
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn list_changed_only_marks_dirty_without_changing_held_snapshot() {
    let runtime = McpRuntime::new(map([list_changed("docs")]), std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let held = runtime.snapshot();
    assert!(held.generation >= 1);
    let held_names = held
        .registrations
        .iter()
        .map(|tool| tool.tool.id().to_string())
        .collect::<Vec<_>>();
    wait_until(|| runtime.is_dirty()).await;
    let after_dirty = runtime.snapshot();
    assert_eq!(after_dirty.generation, held.generation);
    assert_eq!(
        after_dirty
            .registrations
            .iter()
            .map(|tool| tool.tool.id().to_string())
            .collect::<Vec<_>>(),
        held_names
    );
    assert_eq!(runtime.refresh_dirty_count(), 0);

    let echo = held
        .registrations
        .iter()
        .find(|tool| tool.tool.id() == "docs__echo")
        .expect("held echo");
    let result = echo
        .tool
        .call(
            ToolContext::new(PathBuf::from("."), CancellationToken::new()),
            serde_json::json!({"held": true}),
        )
        .await;
    assert!(result.ok, "{}", result.prompt_text);
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn refresh_dirty_increases_generation_and_failed_refresh_drops_that_server() {
    let runtime = McpRuntime::new(
        map([fail_refresh("docs"), healthy("ok")]),
        std::env::temp_dir(),
    );
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let before = runtime.snapshot();
    assert!(before.generation >= 1);
    assert!(tool_names(&runtime).contains(&"docs__echo".to_string()));
    assert!(tool_names(&runtime).contains(&"ok__echo".to_string()));
    wait_until(|| runtime.is_dirty()).await;

    let bridge = ToolBridge::new();
    bridge
        .replace_mcp_tools(before.generation, before.registrations.clone())
        .expect("seed registry");

    runtime.refresh_dirty().await.expect("refresh_dirty");
    assert!(runtime.refresh_dirty_count() >= 1);
    let after = runtime.snapshot();
    assert!(
        after.generation > before.generation,
        "refresh must strictly increase generation"
    );
    assert_eq!(after.statuses.get("docs"), Some(&McpServerStatus::Failed));
    assert_eq!(after.statuses.get("ok"), Some(&McpServerStatus::Ready));
    assert!(!tool_names(&runtime)
        .iter()
        .any(|name| name.starts_with("docs__")));
    assert!(tool_names(&runtime).contains(&"ok__echo".to_string()));

    let equal = bridge.replace_mcp_tools(before.generation, before.registrations.clone());
    assert!(
        matches!(equal, Err(tools::RegistrationError::StaleGeneration { .. })),
        "{equal:?}"
    );
    bridge
        .replace_mcp_tools(after.generation, after.registrations.clone())
        .expect("fresh generation");
    let lower = bridge.replace_mcp_tools(before.generation, before.registrations);
    assert!(
        matches!(
            lower,
            Err(tools::RegistrationError::StaleGeneration { current, attempted })
                if current == after.generation && attempted == before.generation
        ),
        "{lower:?}"
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn refresh_keeps_dirty_when_list_changed_arrives_during_wait() {
    let runtime = McpRuntime::new(map([notify_during_refresh("docs")]), std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    wait_until(|| runtime.is_dirty()).await;
    runtime.refresh_dirty().await.expect("refresh");
    assert!(
        runtime.is_dirty(),
        "a list_changed received during refresh must keep the server dirty"
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn initialize_failure_preserves_last_error() {
    let mut config = McpServerConfig::stdio("docs", "/no/such/mcp-server");
    config.startup_timeout_sec = 2;
    let runtime = McpRuntime::new(map([config]), std::env::temp_dir());
    let _ = runtime.initialize(CancellationToken::new()).await;
    let docs = runtime
        .status_list()
        .into_iter()
        .find(|server| server.name == "docs")
        .expect("docs status");
    assert_eq!(docs.status, McpServerStatus::Failed);
    let error = docs
        .last_error
        .expect("Failed initialize must keep last_error");
    assert!(
        !error.is_empty(),
        "last_error must describe the spawn/handshake failure"
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn closing_invalid_catalog_preserves_the_original_startup_error() {
    let mut config = healthy("docs");
    config
        .env
        .insert("FIXTURE_MODE".into(), "repeat_cursor".into());
    let runtime = McpRuntime::new(map([config]), std::env::temp_dir());
    runtime.initialize(CancellationToken::new()).await.unwrap();
    let snapshot = runtime.snapshot();
    runtime.shutdown().await.unwrap();
    assert_eq!(snapshot.statuses["docs"], McpServerStatus::Failed);
    assert!(snapshot.last_errors["docs"].contains("repeated tools/list cursor"));
    assert!(snapshot.registrations.is_empty());
}

#[tokio::test]
async fn reconnect_honors_cancel_during_handshake() {
    let mut config = hang_list("docs");
    config.startup_timeout_sec = 8;
    let runtime = McpRuntime::with_startup_limits(
        map([config]),
        std::env::temp_dir(),
        4,
        Duration::from_secs(1),
    );
    let _ = runtime.initialize(CancellationToken::new()).await;
    assert_eq!(
        runtime.snapshot().statuses.get("docs"),
        Some(&McpServerStatus::Failed)
    );

    let cancel = CancellationToken::new();
    let reconnect = {
        let runtime = runtime.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { runtime.reconnect("docs", cancel).await })
    };
    wait_until(|| runtime.snapshot().statuses.get("docs") == Some(&McpServerStatus::Connecting))
        .await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), reconnect)
        .await
        .expect("cancelled reconnect must not wait for startup timeout")
        .expect("join");
    assert!(
        matches!(result, Err(mcp::McpError::Cancelled)),
        "{result:?}"
    );
    let snap = runtime.snapshot();
    assert_ne!(
        snap.statuses.get("docs"),
        Some(&McpServerStatus::Connecting),
        "cancelled reconnect must not leave Connecting"
    );
    assert!(
        snap.generation > 0,
        "cancelled reconnect must bump generation so the bridge can drop dead adapters"
    );
    assert!(
        snap.registrations.is_empty(),
        "cancelled reconnect must not keep tools from the closed connection"
    );
    assert!(
        !runtime.is_dirty(),
        "cancelled reconnect must not leave a sticky dirty flag"
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn invoke_sends_one_rpc_and_cancel_does_not_retry() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls.log");
    let runtime = McpRuntime::new(map([hang_call("hang", &log)]), std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let snap = runtime.snapshot();
    let echo = snap
        .registrations
        .iter()
        .find(|tool| tool.tool.id() == "hang__echo")
        .expect("hang echo")
        .clone();
    let cancel = CancellationToken::new();
    let call = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            echo.tool
                .call(
                    ToolContext::new(PathBuf::from("."), cancel),
                    serde_json::json!({}),
                )
                .await
        })
    };
    wait_until(|| log.exists() && std::fs::read_to_string(&log).unwrap().contains("echo")).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .expect("call finished")
        .expect("join");
    assert!(!result.ok);
    let body = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        body.lines().filter(|line| *line == "echo").count(),
        1,
        "one invoke must send one RPC: {body}"
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn dropping_last_runtime_releases_clients_and_server_processes() {
    let runtime = McpRuntime::new(map([healthy("docs")]), std::env::temp_dir());
    runtime.initialize(CancellationToken::new()).await.unwrap();
    let client = runtime.connected_client("docs").unwrap();
    let pid = client.child_pid();
    let weak = Arc::downgrade(&client);
    drop(client);
    let last = runtime.clone();
    drop(runtime);
    assert!(weak.upgrade().is_some());
    drop(last);
    if let Some(client) = weak.upgrade() {
        client.shutdown().await.unwrap();
        panic!("the list-change listener retained the client");
    }
    wait_until(|| !process_alive(pid)).await;
}

#[tokio::test]
async fn refresh_after_reconnect_commits_to_the_configured_slot() {
    let runtime = McpRuntime::new(
        BTreeMap::from([("slot".into(), grow_on_refresh("docs", 9))]),
        std::env::temp_dir(),
    );
    runtime
        .reconnect("slot", CancellationToken::new())
        .await
        .unwrap();
    let client = runtime.connected_client("slot").unwrap();
    assert_eq!(client.registrations().unwrap().len(), 2);
    runtime.mark_dirty("slot");
    runtime.refresh_dirty().await.unwrap();
    let names: Vec<_> = client
        .registrations()
        .unwrap()
        .iter()
        .map(|tool| tool.tool.id().to_owned())
        .collect();
    assert_eq!(names.len(), 9);
    assert_eq!(tool_names(&runtime), names);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn refresh_from_previous_connection_cannot_evict_the_replacement() {
    let runtime = McpRuntime::new(map([hang_refresh("docs")]), std::env::temp_dir());
    runtime.initialize(CancellationToken::new()).await.unwrap();
    runtime.mark_dirty("docs");
    let mut refresh = Box::pin(runtime.refresh_dirty());
    assert!(futures::poll!(&mut refresh).is_pending());
    runtime
        .reconnect("docs", CancellationToken::new())
        .await
        .unwrap();
    let replacement = runtime.connected_client("docs").unwrap();
    let _ = refresh.await;
    let current = runtime.connected_client("docs");
    let status = runtime.snapshot().statuses["docs"];
    runtime.shutdown().await.unwrap();
    assert_eq!(status, McpServerStatus::Ready);
    assert!(current.is_some_and(|client| Arc::ptr_eq(&client, &replacement)));
}

#[tokio::test]
async fn manual_change_during_refresh_requires_another_refresh() {
    let runtime = McpRuntime::new(map([healthy("docs")]), std::env::temp_dir());
    runtime.initialize(CancellationToken::new()).await.unwrap();
    runtime.mark_dirty("docs");
    let mut refresh = Box::pin(runtime.refresh_dirty());
    assert!(futures::poll!(&mut refresh).is_pending());
    runtime.mark_dirty("docs");
    refresh.await.unwrap();
    assert!(runtime.is_dirty(), "a newer invalidation was lost");
    runtime.refresh_dirty().await.unwrap();
    assert!(!runtime.is_dirty());
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn dropping_a_connection_attempt_does_not_leave_connecting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let runtime = McpRuntime::new(
        map([McpServerConfig::http("docs", url)]),
        std::env::temp_dir(),
    );
    for initial in [true, false] {
        let mut attempt = Box::pin(async {
            if initial {
                runtime.initialize(CancellationToken::new()).await
            } else {
                runtime.reconnect("docs", CancellationToken::new()).await
            }
        });
        assert!(futures::poll!(&mut attempt).is_pending());
        assert_eq!(
            runtime.snapshot().statuses["docs"],
            McpServerStatus::Connecting
        );
        drop(attempt);
        assert_eq!(runtime.snapshot().generation, 0, "no catalog was published");
        assert_eq!(
            runtime.snapshot().statuses["docs"],
            McpServerStatus::Stopped
        );
    }
}

#[tokio::test]
async fn dropping_superseded_reconnect_leaves_the_new_attempt_in_control() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let runtime = McpRuntime::new(
        map([McpServerConfig::http("docs", url)]),
        std::env::temp_dir(),
    );
    let mut older = Box::pin(runtime.reconnect("docs", CancellationToken::new()));
    let mut newer = Box::pin(runtime.reconnect("docs", CancellationToken::new()));
    assert!(futures::poll!(&mut older).is_pending());
    assert!(futures::poll!(&mut newer).is_pending());
    drop(older);
    assert_eq!(
        runtime.snapshot().statuses["docs"],
        McpServerStatus::Connecting
    );
    drop(newer);
    assert_eq!(
        runtime.snapshot().statuses["docs"],
        McpServerStatus::Stopped
    );
}

#[tokio::test]
async fn shutdown_reaps_within_grace_and_old_arc_does_not_block_it() {
    let runtime = McpRuntime::new(map([healthy("ok")]), std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let snap = runtime.snapshot();
    let pids = runtime.child_pids();
    assert!(!pids.is_empty());
    let echo = Arc::new(
        snap.registrations
            .iter()
            .find(|tool| tool.tool.id() == "ok__echo")
            .expect("echo")
            .clone(),
    );
    runtime.shutdown().await.expect("shutdown");
    tokio::time::sleep(Duration::from_millis(100)).await;
    for pid in pids {
        assert!(!process_alive(pid), "child {pid} should be reaped");
    }
    let result = echo
        .tool
        .call(
            ToolContext::new(PathBuf::from("."), CancellationToken::new()),
            serde_json::json!({"q": "after"}),
        )
        .await;
    assert!(!result.ok);
    assert!(
        result.prompt_text.to_lowercase().contains("unknown")
            || result.summary.to_lowercase().contains("cancel")
            || result.prompt_text.to_lowercase().contains("cancel"),
        "disconnect must not claim remote undo: {} / {}",
        result.prompt_text,
        result.summary
    );
}

#[tokio::test]
async fn shutdown_discards_late_connections() {
    let mut delayed = hang_list("late");
    delayed.env.insert("LIST_DELAY_MS".into(), "1500".into());
    delayed.env.insert("FIXTURE_MODE".into(), "normal".into());
    delayed.startup_timeout_sec = 10;
    let runtime = McpRuntime::new(map([delayed]), std::env::temp_dir());
    let init = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.initialize(CancellationToken::new()).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    runtime.shutdown().await.expect("shutdown");
    let _ = tokio::time::timeout(Duration::from_secs(3), init).await;
    let snap = runtime.snapshot();
    assert_ne!(snap.statuses.get("late"), Some(&McpServerStatus::Ready));
    assert!(snap.registrations.is_empty());
    for pid in runtime.child_pids() {
        assert!(!process_alive(pid), "late pid {pid} should be closed");
    }
}

#[tokio::test]
async fn transport_error_is_result_unknown() {
    let mut config = stdio("gone", fixture_fault_bin());
    config
        .env
        .insert("FIXTURE_MODE".into(), "invalid_json".into());
    config.startup_timeout_sec = 2;
    let runtime = McpRuntime::new(map([config]), std::env::temp_dir());
    let _ = runtime.initialize(CancellationToken::new()).await;
    let snap = runtime.snapshot();
    assert_ne!(snap.statuses.get("gone"), Some(&McpServerStatus::Ready));
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn session_catalog_limit_fails_overflowing_server() {
    let runtime = McpRuntime::new(
        map([bulk("alpha", 256), bulk("beta", 256), bulk("omega", 256)]),
        std::env::temp_dir(),
    );
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let snap = runtime.snapshot();
    assert_eq!(
        snap.statuses.get("alpha"),
        Some(&McpServerStatus::Ready),
        "statuses={:?}",
        snap.statuses
    );
    assert_eq!(
        snap.statuses.get("beta"),
        Some(&McpServerStatus::Ready),
        "statuses={:?}",
        snap.statuses
    );
    assert_eq!(
        snap.statuses.get("omega"),
        Some(&McpServerStatus::Failed),
        "overflowing server must be Failed, not Ready with zero tools: {:?}",
        snap.statuses
    );
    let omega = runtime
        .status_list()
        .into_iter()
        .find(|server| server.name == "omega")
        .expect("omega status");
    assert_eq!(omega.tool_count, 0);
    assert_eq!(omega.status, McpServerStatus::Failed);
    let error = omega.last_error.expect("CatalogLimit must be visible");
    assert!(
        error.to_lowercase().contains("catalog limit") || error.contains("512"),
        "expected CatalogLimit diagnosis, got {error}"
    );
    let names = tool_names(&runtime);
    assert_eq!(names.len(), 512, "{names:?}");
    assert!(names.iter().any(|name| name == "alpha__t000"));
    assert!(names.iter().any(|name| name == "beta__t000"));
    assert!(!names.iter().any(|name| name.starts_with("omega__")));
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn review_fix_helper_tools_do_not_spend_session_tool_budget() {
    let mut helper_a = bulk("a-helper", 256);
    helper_a.role = McpServerRole::WorkspaceHelper;
    let mut helper_b = bulk("b-helper", 256);
    helper_b.role = McpServerRole::WorkspaceHelper;
    let docs = bulk("z-docs", 1);
    let runtime = McpRuntime::new(map([helper_a, helper_b, docs]), std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let snap = runtime.snapshot();
    assert_eq!(
        snap.statuses.get("a-helper"),
        Some(&McpServerStatus::Ready),
        "helper must stay ready: {:?}",
        snap.statuses
    );
    assert_eq!(
        snap.statuses.get("b-helper"),
        Some(&McpServerStatus::Ready),
        "helper must stay ready: {:?}",
        snap.statuses
    );
    assert_eq!(
        snap.statuses.get("z-docs"),
        Some(&McpServerStatus::Ready),
        "helper registrations crowded out the later model server: statuses={:?} errors={:?}",
        snap.statuses,
        snap.last_errors
    );
    let names = tool_names(&runtime);
    assert!(
        names
            .iter()
            .all(|name| !name.starts_with("a-helper__") && !name.starts_with("b-helper__")),
        "helper tools entered the model catalog: {names:?}"
    );
    assert_eq!(names, vec!["z-docs__t000".to_string()], "{names:?}");
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn refresh_does_not_evict_unrelated_ready_servers() {
    let runtime = McpRuntime::new(
        map([
            grow_on_refresh("alpha", 256),
            bulk("beta", 1),
            bulk("gamma", 256),
        ]),
        std::env::temp_dir(),
    );
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    wait_until(|| runtime.is_dirty()).await;
    assert_eq!(
        runtime.snapshot().statuses.get("gamma"),
        Some(&McpServerStatus::Ready)
    );
    runtime.refresh_dirty().await.expect("refresh");
    let snap = runtime.snapshot();
    assert_eq!(
        snap.statuses.get("gamma"),
        Some(&McpServerStatus::Ready),
        "refreshing alpha must not take down gamma: {:?}",
        snap.statuses
    );
    assert_ne!(
        snap.statuses.get("alpha"),
        Some(&McpServerStatus::Ready),
        "the grown catalog that no longer fits leftover budget must be the one failed: {:?}",
        snap.statuses
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelling_a_later_refresh_page_keeps_the_earlier_client_catalog_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("beta.log");
    let mut beta = hang_refresh("beta");
    beta.env
        .insert("CALL_LOG".into(), log.display().to_string());
    let runtime = McpRuntime::new(
        map([grow_on_refresh("alpha", 9), beta]),
        dir.path().to_owned(),
    );
    runtime.initialize(CancellationToken::new()).await.unwrap();
    let alpha = runtime.connected_client("alpha").unwrap();
    assert_eq!(alpha.registrations().unwrap().len(), 2);
    let before = tool_names(&runtime);
    let lists = || {
        std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|line| *line == "list")
            .count()
    };
    let initial = lists();
    runtime.mark_dirty("alpha");
    runtime.mark_dirty("beta");
    let cancel = CancellationToken::new();
    let mut refresh = Box::pin(runtime.refresh_dirty_with_cancel(cancel.clone()));
    // Alpha has returned a larger catalog when the second server gets its request.
    tokio::select! {
        result = &mut refresh => panic!("refresh finished too soon: {result:?}"),
        _ = wait_until(|| lists() > initial) => {}
    }
    cancel.cancel();
    assert!(matches!(refresh.await, Err(mcp::McpError::Cancelled)));
    assert_eq!(tool_names(&runtime), before);
    assert_eq!(alpha.registrations().unwrap().len(), 2);
    runtime.refresh_dirty().await.unwrap();
    assert_eq!(alpha.registrations().unwrap().len(), 9);
    assert_eq!(
        tool_names(&runtime)
            .iter()
            .filter(|name| name.starts_with("alpha__"))
            .count(),
        9
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_refresh_does_not_commit_or_drop_clients() {
    let runtime = McpRuntime::new(
        map([hang_refresh("alpha"), hang_refresh("beta")]),
        std::env::temp_dir(),
    );
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    wait_until(|| runtime.is_dirty()).await;
    let before = runtime.snapshot();
    let pids = runtime.child_pids();
    let cancel = CancellationToken::new();
    let refresh = {
        let runtime = runtime.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { runtime.refresh_dirty_with_cancel(cancel).await })
    };
    tokio::time::sleep(Duration::from_millis(80)).await;
    cancel.cancel();
    let err = refresh.await.expect("join").expect_err("cancelled");
    assert!(matches!(err, mcp::McpError::Cancelled), "{err:?}");
    let after = runtime.snapshot();
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.statuses.get("alpha"), Some(&McpServerStatus::Ready));
    assert_eq!(after.statuses.get("beta"), Some(&McpServerStatus::Ready));
    assert!(runtime.is_dirty());
    for pid in pids {
        assert!(process_alive(pid), "child {pid} must still be connected");
    }
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn skipped_illegal_tools_are_diagnosed_and_valid_tools_remain() {
    let runtime = McpRuntime::new(map([skip_invalid("docs")]), std::env::temp_dir());
    runtime
        .initialize(CancellationToken::new())
        .await
        .expect("initialize");
    let snap = runtime.snapshot();
    assert_eq!(snap.statuses.get("docs"), Some(&McpServerStatus::Ready));
    let names = tool_names(&runtime);
    assert!(names.contains(&"docs__echo".to_string()), "{names:?}");
    assert!(names.contains(&"docs__fail".to_string()), "{names:?}");
    assert!(!names.iter().any(|name| name.contains("bad__name")));
    assert!(!names.iter().any(|name| name.ends_with("__arr")));
    let docs = runtime
        .status_list()
        .into_iter()
        .find(|server| server.name == "docs")
        .expect("docs status");
    let error = docs.last_error.expect("skipped tools must be diagnosed");
    assert!(
        error.contains("bad__name"),
        "illegal name must be diagnosed: {error}"
    );
    assert!(
        error.contains("arr") && error.to_lowercase().contains("object"),
        "non-object schema must be diagnosed: {error}"
    );
    runtime.shutdown().await.expect("shutdown");
}
