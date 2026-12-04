use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use protocol::ExecutionOwner;
use tokio_util::sync::CancellationToken;

use crate::paths::normalize_path;
use crate::registry::{RegisteredTool, ToolOrigin};

pub const AUTO_ALLOW_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "get_task_output",
    "kill_task",
    "load_skill",
    "todo_write",
    "ask_user",
    "tool_search",
    "spawn_agent",
    "send_agent_message",
    "interrupt_agent",
    "list_agents",
    "wait_agent",
];

pub fn is_auto_allow(name: &str) -> bool {
    AUTO_ALLOW_TOOLS.contains(&name)
}

pub fn is_edit_tool(name: &str) -> bool {
    matches!(name, "write_file" | "edit_file")
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum PermissionGrant {
    Path {
        tool: String,
        path: String,
    },
    Command {
        command: String,
    },
    McpTool {
        server: String,
        tool: String,
        config_fingerprint: String,
    },
}

impl fmt::Debug for PermissionGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path { tool, path } => f
                .debug_struct("Path")
                .field("tool", tool)
                .field("path", path)
                .finish(),
            Self::Command { command } => {
                f.debug_struct("Command").field("command", command).finish()
            }
            Self::McpTool { server, tool, .. } => f
                .debug_struct("McpTool")
                .field("server", server)
                .field("tool", tool)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum GrantKey {
    Path {
        tool: String,
        path: String,
    },
    Command {
        command: String,
    },
    McpTool {
        server: String,
        tool: String,
        config_fingerprint: String,
    },
}

impl GrantKey {
    fn from_grant(grant: &PermissionGrant) -> Self {
        match grant {
            PermissionGrant::Path { tool, path } => GrantKey::Path {
                tool: tool.clone(),
                path: path.clone(),
            },
            PermissionGrant::Command { command } => GrantKey::Command {
                command: command.clone(),
            },
            PermissionGrant::McpTool {
                server,
                tool,
                config_fingerprint,
            } => GrantKey::McpTool {
                server: server.clone(),
                tool: tool.clone(),
                config_fingerprint: config_fingerprint.clone(),
            },
        }
    }
}

pub fn grant_for(cwd: &Path, name: &str, args: &serde_json::Value) -> Option<PermissionGrant> {
    grant_for_mode(cwd, None, name, args, false)
}

fn grant_for_mode(
    cwd: &Path,
    session_home: Option<&Path>,
    name: &str,
    args: &serde_json::Value,
    remote: bool,
) -> Option<PermissionGrant> {
    match name {
        "write_file" => args
            .get("path")
            .and_then(|value| value.as_str())
            .map(|raw| path_grant(cwd, session_home, name, raw, remote)),
        "edit_file" => args
            .get("file_path")
            .and_then(|value| value.as_str())
            .map(|raw| path_grant(cwd, session_home, "edit_file", raw, remote)),
        "bash" => args
            .get("command")
            .and_then(|value| value.as_str())
            .map(|command| PermissionGrant::Command {
                command: command.to_string(),
            }),
        _ => None,
    }
}

/// Preserve remote logical paths in permission grants and remembered decisions.
pub fn grant_for_registered_mode(
    cwd: &Path,
    tool: &RegisteredTool,
    args: &serde_json::Value,
    remote: bool,
) -> Option<PermissionGrant> {
    grant_for_registered_mode_with_home(cwd, None, tool, args, remote)
}

pub fn grant_for_registered_mode_with_home(
    cwd: &Path,
    session_home: Option<&Path>,
    tool: &RegisteredTool,
    args: &serde_json::Value,
    remote: bool,
) -> Option<PermissionGrant> {
    match &tool.origin {
        ToolOrigin::Mcp {
            server,
            tool: raw,
            config_fingerprint,
        } => Some(PermissionGrant::McpTool {
            server: server.clone(),
            tool: raw.clone(),
            config_fingerprint: config_fingerprint.clone(),
        }),
        ToolOrigin::Builtin | ToolOrigin::SkillLoader => {
            grant_for_mode(cwd, session_home, tool.tool.id(), args, remote)
        }
    }
}

fn path_grant(
    cwd: &Path,
    session_home: Option<&Path>,
    tool: &str,
    raw: &str,
    remote: bool,
) -> PermissionGrant {
    let path = crate::paths::resolve_session_path(cwd, session_home, raw);
    let path = if remote {
        crate::paths::normalize_lexically(&path)
    } else {
        normalize_path(path)
    };
    PermissionGrant::Path {
        tool: tool.to_string(),
        path: path.to_string_lossy().into_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    AllowSession,
    Deny,
    Cancelled,
}

/// Session-scoped approval identity. The memory key also includes namespace,
/// source, and the canonical access range built from `access`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ApprovalScope {
    pub session: String,
    pub workspace: String,
    pub executor: Option<String>,
    pub tool: String,
    pub server: Option<String>,
    pub access: PermissionGrant,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PermissionMemoryKey {
    pub namespace: String,
    pub source: Option<String>,
    pub access_range: String,
    pub scope: ApprovalScope,
}

pub fn workspace_key(path: &Path) -> String {
    crate::paths::normalize_lexically(path)
        .to_string_lossy()
        .into_owned()
}

pub fn access_range(grant: &PermissionGrant) -> Option<String> {
    match grant {
        PermissionGrant::Path { tool, path } if !tool.is_empty() && !path.is_empty() => {
            Some(format!("path:{tool}:{path}"))
        }
        PermissionGrant::Command { command } => {
            let command = command.trim();
            if command.is_empty() {
                None
            } else {
                Some(format!("command:{command}"))
            }
        }
        PermissionGrant::McpTool {
            server,
            tool,
            config_fingerprint,
        } if !server.is_empty() && !tool.is_empty() && !config_fingerprint.is_empty() => {
            Some(format!("mcp:{server}:{tool}:{config_fingerprint}"))
        }
        _ => None,
    }
}

pub fn approval_scope(
    session: &str,
    workspace: &Path,
    executor: Option<&str>,
    tool: &str,
    access: PermissionGrant,
) -> ApprovalScope {
    let server = match &access {
        PermissionGrant::McpTool { server, .. } => Some(server.clone()),
        _ => None,
    };
    ApprovalScope {
        session: session.to_string(),
        workspace: workspace_key(workspace),
        executor: executor
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        tool: tool.to_string(),
        server,
        access,
    }
}

pub fn scope_wording(scope: &ApprovalScope) -> String {
    let range = access_range(&scope.access).unwrap_or_else(|| "unspecified".to_string());
    match scope.server.as_deref().filter(|server| !server.is_empty()) {
        Some(server) => format!("{server} {} {range}", scope.tool),
        None => format!("{} {range}", scope.tool),
    }
}

/// Attach a child source without dropping the executor or the access range.
pub fn with_source(scope: &ApprovalScope, source: &str) -> ApprovalScope {
    let mut keyed = scope.clone();
    if !source.is_empty() && !scope.session.contains('\u{1e}') {
        keyed.session = format!("{}\u{1e}{source}", scope.session);
    }
    keyed
}

pub fn split_source(scope: &ApprovalScope) -> (ApprovalScope, Option<String>) {
    match scope.session.split_once('\u{1e}') {
        Some((session, source)) if !source.is_empty() => {
            let mut clean = scope.clone();
            clean.session = session.to_string();
            (clean, Some(source.to_string()))
        }
        _ => (scope.clone(), None),
    }
}

pub fn memory_key(
    namespace: &str,
    source: Option<&str>,
    scope: &ApprovalScope,
) -> Option<PermissionMemoryKey> {
    if namespace.is_empty()
        || scope.session.is_empty()
        || scope.workspace.is_empty()
        || scope.tool.is_empty()
    {
        return None;
    }
    let access_range = access_range(&scope.access)?;
    let source = source.filter(|value| !value.is_empty()).map(str::to_string);
    Some(PermissionMemoryKey {
        namespace: namespace.to_string(),
        source,
        access_range,
        scope: scope.clone(),
    })
}

#[derive(Clone, Debug)]
pub struct PermissionPreview {
    pub call_id: String,
    pub summary: String,
    pub display: Option<crate::ToolDisplayData>,
    /// Child agent that asked, when the request is delegated.
    pub source_agent_id: Option<String>,
    /// Executor captured by the real preflight. Not a guessed child turn.
    pub execution_owner: Option<ExecutionOwner>,
    /// Canonical agent path that asked, when the request is delegated.
    pub source_agent_path: Option<String>,
    /// Originating session ID that asked, when the request is delegated.
    pub source_session_id: Option<String>,
    /// Short sanitized reason when AUTO classifier escalates back to ask the user.
    pub classifier_reason: Option<String>,
}

impl PermissionPreview {
    pub fn new(call_id: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            summary: summary.into(),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
        }
    }
}

#[async_trait]
pub trait PermissionHandle: Send + Sync {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision;
    async fn request_preview(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.request(name, &crate::preview::plain_text_preview(preview), grant)
            .await
    }
    fn set_bypass(&self, on: bool);
    fn bypass(&self) -> bool;
    fn set_accept_edits(&self, on: bool);
    fn accept_edits(&self) -> bool;
    fn set_auto_approve(&self, _on: bool) {}
    fn auto_approve(&self) -> bool {
        false
    }
    fn grant(&self, grant: PermissionGrant);
    fn is_granted(&self, grant: &PermissionGrant) -> bool;
    fn remembered_decision(&self, _scope: &ApprovalScope) -> Option<PermissionDecision> {
        None
    }
    fn remember_decision(&self, _scope: &ApprovalScope, _decision: PermissionDecision) {}
    /// A newly created child must publish its ownership before tool preflight.
    async fn wait_child_publication(&self) -> bool {
        true
    }
    /// A newly created child can ask only after its manager publishes ownership.
    fn hold_child_permissions(&self) {}
    fn release_child_permissions(&self) {}
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    fn child_permission_waiters_for_test(&self) -> usize {
        0
    }
    fn bind_turn(&self, _owner: &ExecutionOwner, _generation: u64, _cancel: &CancellationToken) {}
    fn clear_turn(&self, _owner: &ExecutionOwner, _generation: u64) {}
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AtomicModeState {
    Default = 0,
    AcceptEdits = 1,
    Auto = 2,
    Bypass = 3,
}

/// Thread-safe mutually exclusive permission mode storage shared by
/// permission handles across crates.
pub struct PermissionModeFlags {
    state: AtomicU8,
}

impl Default for PermissionModeFlags {
    fn default() -> Self {
        Self::new_default()
    }
}

impl PermissionModeFlags {
    pub fn new_default() -> Self {
        Self {
            state: AtomicU8::new(AtomicModeState::Default as u8),
        }
    }

    pub fn new_bypass() -> Self {
        Self {
            state: AtomicU8::new(AtomicModeState::Bypass as u8),
        }
    }

    pub fn set_mode_flag(&self, target: AtomicModeState, on: bool) {
        if on {
            self.state.store(target as u8, Ordering::SeqCst);
        } else {
            let _ = self.state.compare_exchange(
                target as u8,
                AtomicModeState::Default as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }

    pub fn set_bypass(&self, on: bool) {
        self.set_mode_flag(AtomicModeState::Bypass, on);
    }

    pub fn bypass(&self) -> bool {
        self.state.load(Ordering::SeqCst) == AtomicModeState::Bypass as u8
    }

    pub fn set_accept_edits(&self, on: bool) {
        self.set_mode_flag(AtomicModeState::AcceptEdits, on);
    }

    pub fn accept_edits(&self) -> bool {
        self.state.load(Ordering::SeqCst) == AtomicModeState::AcceptEdits as u8
    }

    pub fn set_auto_approve(&self, on: bool) {
        self.set_mode_flag(AtomicModeState::Auto, on);
    }

    pub fn auto_approve(&self) -> bool {
        self.state.load(Ordering::SeqCst) == AtomicModeState::Auto as u8
    }

    pub fn apply_flags(&self, bypass: bool, accept_edits: bool, auto_approve: bool) {
        let next = if bypass {
            AtomicModeState::Bypass
        } else if auto_approve {
            AtomicModeState::Auto
        } else if accept_edits {
            AtomicModeState::AcceptEdits
        } else {
            AtomicModeState::Default
        };
        self.state.store(next as u8, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy)]
enum HeadlessMode {
    AlwaysAllow,
    AlwaysDeny,
}

pub struct AtomicPermission {
    mode_state: PermissionModeFlags,
    grants: Mutex<HashSet<GrantKey>>,
    mode: HeadlessMode,
}

impl AtomicPermission {
    pub fn deny_by_default() -> Self {
        Self {
            mode_state: PermissionModeFlags::new_default(),
            grants: Mutex::new(HashSet::new()),
            mode: HeadlessMode::AlwaysDeny,
        }
    }

    pub fn allow_all() -> Self {
        Self {
            mode_state: PermissionModeFlags::new_bypass(),
            grants: Mutex::new(HashSet::new()),
            mode: HeadlessMode::AlwaysAllow,
        }
    }
}

#[async_trait]
impl PermissionHandle for AtomicPermission {
    async fn request(
        &self,
        _name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        match self.mode {
            HeadlessMode::AlwaysAllow => PermissionDecision::Allow,
            HeadlessMode::AlwaysDeny => PermissionDecision::Deny,
        }
    }

    fn set_bypass(&self, on: bool) {
        self.mode_state.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.mode_state.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.mode_state.set_accept_edits(on);
    }

    fn accept_edits(&self) -> bool {
        self.mode_state.accept_edits()
    }

    fn set_auto_approve(&self, on: bool) {
        self.mode_state.set_auto_approve(on);
    }

    fn auto_approve(&self) -> bool {
        self.mode_state.auto_approve()
    }

    fn grant(&self, grant: PermissionGrant) {
        self.grants
            .lock()
            .expect("permission grants")
            .insert(GrantKey::from_grant(&grant));
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("permission grants")
            .contains(&GrantKey::from_grant(grant))
    }
}

#[cfg(test)]
mod preview_compatibility_tests {
    use super::*;

    struct LegacyPermission(Mutex<String>);

    #[async_trait]
    impl PermissionHandle for LegacyPermission {
        async fn request(
            &self,
            _: &str,
            summary: &str,
            _: Option<PermissionGrant>,
        ) -> PermissionDecision {
            *self.0.lock().unwrap() = summary.to_owned();
            PermissionDecision::Deny
        }
        fn set_bypass(&self, _: bool) {}
        fn bypass(&self) -> bool {
            false
        }
        fn set_accept_edits(&self, _: bool) {}
        fn accept_edits(&self) -> bool {
            false
        }
        fn grant(&self, _: PermissionGrant) {}
        fn is_granted(&self, _: &PermissionGrant) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn legacy_permission_receives_command_and_edit_details() {
        let legacy = LegacyPermission(Mutex::new(String::new()));
        let command = format!(
            "echo {}\nprintf done",
            "x".repeat(crate::MAX_DISPLAY_BYTES + 1)
        );
        let preview = PermissionPreview {
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
            call_id: "bash-1".into(),
            summary: "Run command".into(),
            display: Some(crate::ToolDisplayData::Execute(crate::ExecuteDisplay {
                command: command.clone(),
                task_id: None,
                terminal_id: None,
            })),
        };
        assert_eq!(
            legacy.request_preview("bash", &preview, None).await,
            PermissionDecision::Deny
        );
        assert_eq!(
            *legacy.0.lock().unwrap(),
            format!("Run command\n$ {command}")
        );

        let preview = PermissionPreview {
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
            call_id: "edit-1".into(),
            summary: "a.txt".into(),
            display: Some(crate::ToolDisplayData::Edit(crate::EditDisplay {
                path: "a.txt".into(),
                kind: crate::EditKind::Update,
                prior_existence_unknown: false,
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
                hunks: vec![crate::DiffHunk {
                    header: "@@ -1,1 +1,1 @@".into(),
                    lines: vec![
                        crate::DiffLine {
                            old_line: Some(1),
                            new_line: None,
                            kind: crate::DiffLineKind::Delete,
                            text: "old".into(),
                        },
                        crate::DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: crate::DiffLineKind::Insert,
                            text: "new".into(),
                        },
                    ],
                }],
            })),
        };
        legacy.request_preview("edit_file", &preview, None).await;
        assert_eq!(
            *legacy.0.lock().unwrap(),
            "a.txt\n--- a.txt\n+++ a.txt\n@@ -1,1 +1,1 @@\n-old\n+new\n"
        );
        assert!(!legacy.auto_approve());
    }

    #[test]
    fn atomic_permission_mode_flags_are_mutually_exclusive() {
        let perm = AtomicPermission::deny_by_default();
        assert!(!perm.bypass());
        assert!(!perm.accept_edits());
        assert!(!perm.auto_approve());

        perm.set_accept_edits(true);
        assert!(!perm.bypass());
        assert!(perm.accept_edits());
        assert!(!perm.auto_approve());

        perm.set_auto_approve(true);
        assert!(!perm.bypass());
        assert!(!perm.accept_edits());
        assert!(perm.auto_approve());

        // Clearing a non-matching flag must not clear the active Auto mode.
        perm.set_accept_edits(false);
        assert!(perm.auto_approve());
        perm.set_bypass(false);
        assert!(perm.auto_approve());

        perm.set_bypass(true);
        assert!(perm.bypass());
        assert!(!perm.accept_edits());
        assert!(!perm.auto_approve());

        // Clearing matching flag resets to Default.
        perm.set_bypass(false);
        assert!(!perm.bypass());
        assert!(!perm.accept_edits());
        assert!(!perm.auto_approve());

        let allow = AtomicPermission::allow_all();
        assert!(allow.bypass());
        assert!(!allow.accept_edits());
        assert!(!allow.auto_approve());
    }
}
