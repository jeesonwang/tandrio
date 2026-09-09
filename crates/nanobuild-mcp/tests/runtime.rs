use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nanobuild_mcp::{
    fixture_fault_bin, fixture_server_bin, McpRuntime, McpServerConfig, McpServerStatus,
};
use nanobuild_tools::{ToolBridge, ToolContext};
use tokio_util::sync::CancellationToken;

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

fn bulk(name: &str, count: usize) -> McpServerConfig {
    let mut config = healthy(name);
    config.env.insert("FIXTURE_MODE".into(), "bulk".into());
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
        "statuses={:?}",
        snap.statuses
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
        matches!(
            equal,
            Err(nanobuild_tools::RegistrationError::StaleGeneration { .. })
        ),
        "{equal:?}"
    );
    bridge
        .replace_mcp_tools(after.generation, after.registrations.clone())
        .expect("fresh generation");
    let lower = bridge.replace_mcp_tools(before.generation, before.registrations);
    assert!(
        matches!(
            lower,
            Err(nanobuild_tools::RegistrationError::StaleGeneration { current, attempted })
                if current == after.generation && attempted == before.generation
        ),
        "{lower:?}"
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
