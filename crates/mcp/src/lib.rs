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

#[cfg(any(test, feature = "test-support"))]
pub use fixture::{fixture_fault_bin, fixture_server_bin};

#[cfg(any(test, feature = "test-support"))]
mod fixture {
    use std::path::{Path, PathBuf};
    use std::sync::Once;

    /// Returns the MCP server fixture path, building the fixtures if no valid override is set.
    pub fn fixture_server_bin() -> PathBuf {
        fixture_bin("MCP_FIXTURE_SERVER", "mcp_fixture_server")
    }

    /// Returns the MCP fault fixture path, building the fixtures if no valid override is set.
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
        let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
        let workspace_target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        find_fixture_bin_in(
            name,
            target.as_deref(),
            &workspace_target,
            !cfg!(debug_assertions),
        )
    }

    pub(super) fn find_fixture_bin_in(
        name: &str,
        target: Option<&Path>,
        workspace_target: &Path,
        release: bool,
    ) -> Option<PathBuf> {
        // Only the selected build profile is refreshed by auto-build.
        let path = target
            .unwrap_or(workspace_target)
            .join(if release { "release" } else { "debug" })
            .join(bin_name(name));
        path.is_file().then_some(path)
    }

    pub(super) fn ensure_fixture_bins() {
        static BUILD: Once = Once::new();
        BUILD.call_once(|| build_fixture_bins(!cfg!(debug_assertions)));
    }

    pub(super) fn build_fixture_bins(release: bool) {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let mut cmd = std::process::Command::new(cargo);
        cmd.arg("build")
            .args(["--profile", if release { "release" } else { "dev" }])
            .arg("--manifest-path")
            .arg(&manifest)
            .arg("--bins")
            .arg("--features")
            .arg("fixture-server")
            .arg("--offline")
            .arg("--locked");
        if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
            cmd.env("CARGO_TARGET_DIR", dir);
        }
        match cmd.status() {
            Ok(status) if status.success() => {}
            Ok(status) => panic!("failed to auto-build MCP fixtures: {status}"),
            Err(err) => panic!("failed to spawn cargo to build MCP fixtures: {err}"),
        }
    }

    pub(super) fn bin_name(name: &str) -> String {
        if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        }
    }
}

#[cfg(test)]
mod fixture_path_tests {
    use std::path::{Path, PathBuf};

    use super::fixture::{bin_name, find_fixture_bin_in};
    #[cfg(unix)]
    use super::fixture::{build_fixture_bins, ensure_fixture_bins};
    use super::{fixture_fault_bin, fixture_server_bin};

    fn fixture_file(root: &Path, profile: &str, name: &str) -> PathBuf {
        let path = root.join(profile).join(bin_name(name));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "harmless fixture identity marker").unwrap();
        path
    }

    #[test]
    fn explicit_target_does_not_fall_back_to_workspace_binary() {
        for (release, profile) in [(false, "debug"), (true, "release")] {
            let target = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let fallback = fixture_file(workspace.path(), profile, "mcp_fixture_server");
            assert_eq!(
                find_fixture_bin_in(
                    "mcp_fixture_server",
                    Some(target.path()),
                    workspace.path(),
                    release
                ),
                None
            );
            assert_eq!(
                find_fixture_bin_in("mcp_fixture_server", None, workspace.path(), release),
                Some(fallback)
            );
            let current = fixture_file(target.path(), profile, "mcp_fixture_server");
            assert_eq!(
                find_fixture_bin_in(
                    "mcp_fixture_server",
                    Some(target.path()),
                    workspace.path(),
                    release
                ),
                Some(current)
            );
        }
    }

    #[test]
    fn stale_release_fixture_is_never_selected_by_debug_auto_build() {
        let target = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        fixture_file(target.path(), "release", "mcp_fixture_server");
        assert_eq!(
            find_fixture_bin_in(
                "mcp_fixture_server",
                Some(target.path()),
                workspace.path(),
                false
            ),
            None,
            "auto-build refreshes debug, so an old release file cannot be selected"
        );
        let current = fixture_file(target.path(), "debug", "mcp_fixture_server");
        assert_eq!(
            find_fixture_bin_in(
                "mcp_fixture_server",
                Some(target.path()),
                workspace.path(),
                false
            ),
            Some(current)
        );
    }

    #[test]
    fn auto_build_check_isolates_inherited_overrides() {
        let overrides = tempfile::tempdir().unwrap();
        let server = fixture_file(overrides.path(), "release", "server");
        let fault = fixture_file(overrides.path(), "release", "fault");
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fixture_path_tests::fixture_auto_build_uses_current_target",
                "--nocapture",
            ])
            .env("MCP_FIXTURE_SERVER", server)
            .env("MCP_FIXTURE_FAULT", fault)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn valid_fixture_overrides_skip_auto_build() {
        const CHILD: &str = "MCP_VALID_OVERRIDE_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(
                fixture_server_bin(),
                PathBuf::from(std::env::var_os("MCP_FIXTURE_SERVER").unwrap())
            );
            assert_eq!(
                fixture_fault_bin(),
                PathBuf::from(std::env::var_os("MCP_FIXTURE_FAULT").unwrap())
            );
            return;
        }
        let overrides = tempfile::tempdir().unwrap();
        let server = fixture_file(overrides.path(), "release", "server");
        let fault = fixture_file(overrides.path(), "release", "fault");
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fixture_path_tests::valid_fixture_overrides_skip_auto_build",
            ])
            .env(CHILD, "1")
            .env("MCP_FIXTURE_SERVER", server)
            .env("MCP_FIXTURE_FAULT", fault)
            .env("CARGO", overrides.path().join("nonexistent-cargo"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn fixture_auto_build_uses_current_target() {
        const CHILD: &str = "MCP_CURRENT_BUILD_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fixture_path_tests::fixture_auto_build_uses_current_target",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("MCP_FIXTURE_SERVER")
                .env_remove("MCP_FIXTURE_FAULT")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
        for (name, path) in [
            ("mcp_fixture_server", fixture_server_bin()),
            ("mcp_fixture_fault", fixture_fault_bin()),
        ] {
            assert_eq!(
                path.canonicalize().expect("built fixture"),
                target
                    .join(if cfg!(debug_assertions) {
                        "debug"
                    } else {
                        "release"
                    })
                    .join(bin_name(name))
                    .canonicalize()
                    .expect("current target fixture"),
                "fixture must come from the current target"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn release_auto_build_refreshes_the_selected_profile() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "MCP_RELEASE_BUILD_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            build_fixture_bins(true);
            let target = PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
            let path =
                find_fixture_bin_in("mcp_fixture_server", Some(&target), &target, true).unwrap();
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                "current-release-build"
            );
            assert_eq!(
                std::fs::read_to_string(target.join("debug").join(bin_name("mcp_fixture_server")))
                    .unwrap(),
                "harmless fixture identity marker"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        fixture_file(temp.path(), "debug", "mcp_fixture_server");
        fixture_file(temp.path(), "release", "mcp_fixture_server");
        let cargo = temp.path().join("cargo-profile-probe");
        std::fs::write(
            &cargo,
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    if [ "$1" = --profile ]; then shift; profile="$1"; fi
    shift
done
if [ "$profile" = dev ]; then profile=debug; fi
printf '%s' 'current-release-build' > "$CARGO_TARGET_DIR/$profile/mcp_fixture_server"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fixture_path_tests::release_auto_build_refreshes_the_selected_profile",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("CARGO", cargo)
            .env("CARGO_TARGET_DIR", temp.path())
            .env_remove("MCP_FIXTURE_SERVER")
            .env_remove("MCP_FIXTURE_FAULT")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn fixture_auto_build_requires_offline_locked_cargo() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "MCP_BUILD_ARGS_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            ensure_fixture_bins();
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let cargo = temp.path().join("cargo-probe");
        let args = temp.path().join("args");
        std::fs::write(
            &cargo,
            r#"#!/bin/sh
printf '%s\n' "$@" > "$MCP_BUILD_ARGS_CAPTURE"
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fixture_path_tests::fixture_auto_build_requires_offline_locked_cargo",
            ])
            .env(CHILD, "1")
            .env("CARGO", cargo)
            .env("MCP_BUILD_ARGS_CAPTURE", &args)
            .output()
            .unwrap();
        assert!(
            !result.status.success(),
            "probe Cargo deliberately rejects the build"
        );
        let args = std::fs::read_to_string(args).unwrap();
        assert!(args.lines().collect::<Vec<_>>().windows(2).any(|pair| pair
            == [
                "--profile",
                if cfg!(debug_assertions) {
                    "dev"
                } else {
                    "release"
                }
            ]));
        assert!(args.lines().any(|arg| arg == "--offline"));
        assert!(
            args.lines().any(|arg| arg == "--locked"),
            "fixture build must not update the lockfile"
        );
    }
}
