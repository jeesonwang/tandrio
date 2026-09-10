mod adapter;
mod catalog;
mod client;
mod config;
mod http;
mod names;
mod output;
mod runtime;
mod stdio;

pub use adapter::McpToolAdapter;
pub use catalog::normalize_input_schema;
pub use client::McpClient;
pub use config::{
    config_fingerprint, resolve_http_config, McpError, McpServerConfig, ResolvedHttpConfig,
    ResolvedSecrets, DEFAULT_STARTUP_TIMEOUT_SEC, DEFAULT_TOOL_TIMEOUT_SEC, MAX_TIMEOUT_SEC,
    MIN_TIMEOUT_SEC,
};
pub use names::qualified_name;
pub use output::render_result;
pub use runtime::{
    redact_status_error, McpRuntime, McpRuntimeSnapshot, McpServerInfo, McpServerStatus,
};

use std::path::{Path, PathBuf};
use std::sync::Once;

pub const MAX_RPC_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PAGES_PER_SERVER: usize = 100;
pub const MAX_TOOLS_PER_SERVER: usize = 256;
pub const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
pub const MAX_PROMPT_TEXT_BYTES: usize = 256 * 1024;
pub const MAX_SUMMARY_BYTES: usize = 1024;
pub const MAX_STDERR_TAIL_BYTES: usize = 16 * 1024;
pub const SHUTDOWN_GRACE_SECS: u64 = 2;
pub const MAX_CONCURRENT_STARTUPS: usize = 4;
pub const SESSION_STARTUP_DEADLINE_SECS: u64 = 30;
pub const MAX_TOOLS_PER_SESSION: usize = 512;
pub const MAX_SESSION_SCHEMA_BYTES: usize = 512 * 1024;

pub fn fixture_server_bin() -> PathBuf {
    fixture_bin(
        "NANOBUILD_MCP_FIXTURE_SERVER",
        "nanobuild_mcp_fixture_server",
    )
}

pub fn fixture_fault_bin() -> PathBuf {
    fixture_bin("NANOBUILD_MCP_FIXTURE_FAULT", "nanobuild_mcp_fixture_fault")
}

fn fixture_bin(env_key: &str, name: &str) -> PathBuf {
    if let Ok(path) = std::env::var(env_key) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return path;
        }
    }

    // Always ask Cargo; existence of a previous binary is not freshness.
    ensure_fixture_bins();
    if let Some(path) = find_fixture_bin(name) {
        return path;
    }

    panic!(
        "MCP fixture `{}` not found after auto-build. Run `cargo build -p nanobuild-mcp --bins --features fixture-server`.",
        bin_name(name)
    );
}

fn find_fixture_bin(name: &str) -> Option<PathBuf> {
    let exe = bin_name(name);
    let mut candidates = Vec::new();
    if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
        push_profile_bins(&mut candidates, Path::new(&dir), &exe);
    }
    let workspace_target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
    push_profile_bins(&mut candidates, &workspace_target, &exe);
    candidates.into_iter().find(|path| path.is_file())
}

fn ensure_fixture_bins() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let mut cmd = std::process::Command::new(cargo);
        cmd.arg("build")
            .arg("--manifest-path")
            .arg(&manifest)
            .arg("--bins")
            .arg("--features")
            .arg("fixture-server")
            .arg("--offline");
        if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
            cmd.env("CARGO_TARGET_DIR", dir);
        }
        match cmd.status() {
            Ok(status) if status.success() => {}
            Ok(status) => panic!("failed to auto-build MCP fixtures: {status}"),
            Err(err) => panic!("failed to spawn cargo to build MCP fixtures: {err}"),
        }
    });
}

fn bin_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn push_profile_bins(candidates: &mut Vec<PathBuf>, target: &Path, exe: &str) {
    let debug = target.join("debug").join(exe);
    let release = target.join("release").join(exe);
    if cfg!(debug_assertions) {
        candidates.push(debug);
        candidates.push(release);
    } else {
        candidates.push(release);
        candidates.push(debug);
    }
}
