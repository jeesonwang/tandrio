mod adapter;
mod catalog;
mod client;
mod config;
mod helper_client;
mod http;
mod interaction;
mod names;
mod output;
mod resources;
mod runtime;
mod scope;
mod sse;
mod stdio;
mod transport;
mod workspace_backend;

pub use adapter::{
    insert_controlled_tool, prepare_image_blocks, read_mcp_resource_tool, McpToolAdapter,
    ResourcePermit, ResourceToolConfig,
};
pub use catalog::normalize_input_schema;
pub use client::McpClient;
pub use config::{
    config_fingerprint, resolve_http_config, role_from_config, McpError, McpProtocolGeneration,
    McpServerConfig, McpServerRole, ResolvedHttpConfig, ResolvedSecrets,
    DEFAULT_STARTUP_TIMEOUT_SEC, DEFAULT_TOOL_TIMEOUT_SEC, MAX_TIMEOUT_SEC, MIN_TIMEOUT_SEC,
};
pub use helper_client::HelperClient;
pub use interaction::{
    dispatch_mcp_input, record_elicitation_event, split_mcp_input, McpElicitation,
    McpElicitationEvent, McpElicitationReply, McpElicitationScope, McpInbound, McpInteractionError,
    McpInteractionHandler, McpSource, MAX_ELICITATION_EVENTS,
};
pub use names::qualified_name;
pub use output::{render_result, render_result_with_images, PreparedImageBlock};
pub use resources::{
    McpResourceAccess, McpResourceCatalog, McpResourceContent, McpResourceDescriptor,
    McpResourcePage, McpResourceService, McpResourceSubscription, MAX_RESOURCE_CONTENT_BYTES,
};
pub use runtime::{
    redact_status_error, McpRuntime, McpRuntimeSnapshot, McpServerInfo, McpServerStatus,
};
pub use scope::{
    bind_reverse_scope, typed_id, OutboundScope, ReverseBindError, ReverseOrigin, ReverseScope,
    ReverseSource,
};
pub use transport::{
    McpMessageTransport, McpNotification, McpNotificationStream, McpReverseOrigin,
    McpReverseRequest, McpReverseStream, McpRpcError,
};
pub use workspace_backend::{McpRuntimeBinding, McpWorkspaceBackend, McpWorkspaceBinding};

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
    fixture_bin("MCP_FIXTURE_SERVER", "mcp_fixture_server")
}

pub fn fixture_fault_bin() -> PathBuf {
    fixture_bin("MCP_FIXTURE_FAULT", "mcp_fixture_fault")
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
        "MCP fixture `{}` not found after auto-build. Run `cargo build -p mcp --bins --features fixture-server`.",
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
