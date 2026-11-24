use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::paths::{normalize_path, resolve_path};
use crate::registry::{RegisteredTool, ToolOrigin};

pub const AUTO_ALLOW_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "get_task_output",
    "kill_task",
    "load_skill",
    "todo_write",
    "spawn_subagent",
    "send_subagent_message",
    "wait_subagent",
    "interrupt_subagent",
    "list_subagents",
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
    matches!(name, "write_file" | "search_replace")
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
    match name {
        "write_file" => args
            .get("path")
            .and_then(|value| value.as_str())
            .map(|raw| path_grant(cwd, name, raw)),
        "search_replace" => args
            .get("file_path")
            .and_then(|value| value.as_str())
            .map(|raw| path_grant(cwd, "search_replace", raw)),
        "bash" => args
            .get("command")
            .and_then(|value| value.as_str())
            .map(|command| PermissionGrant::Command {
                command: command.to_string(),
            }),
        _ => None,
    }
}

pub fn grant_for_registered(
    cwd: &Path,
    tool: &RegisteredTool,
    args: &serde_json::Value,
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
        ToolOrigin::Builtin | ToolOrigin::SkillLoader => grant_for(cwd, tool.tool.id(), args),
    }
}

fn path_grant(cwd: &Path, tool: &str, raw: &str) -> PermissionGrant {
    PermissionGrant::Path {
        tool: tool.to_string(),
        path: normalize_path(resolve_path(cwd, raw))
            .to_string_lossy()
            .into_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    AllowSession,
    Deny,
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct PermissionPreview {
    pub call_id: String,
    pub summary: String,
    pub display: Option<crate::ToolDisplayData>,
    /// Child agent that asked, when the request is delegated.
    pub source_agent_id: Option<String>,
    /// Canonical agent path that asked, when the request is delegated.
    pub source_agent_path: Option<String>,
    /// Originating session ID that asked, when the request is delegated.
    pub source_session_id: Option<String>,
}

impl PermissionPreview {
    pub fn new(call_id: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            summary: summary.into(),
            display: None,
            source_agent_id: None,
            source_agent_path: None,
            source_session_id: None,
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
    fn grant(&self, grant: PermissionGrant);
    fn is_granted(&self, grant: &PermissionGrant) -> bool;
}

#[derive(Clone, Copy)]
enum HeadlessMode {
    AlwaysAllow,
    AlwaysDeny,
}

pub struct AtomicPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<HashSet<GrantKey>>,
    mode: HeadlessMode,
}

impl AtomicPermission {
    pub fn deny_by_default() -> Self {
        Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(HashSet::new()),
            mode: HeadlessMode::AlwaysDeny,
        }
    }

    pub fn allow_all() -> Self {
        Self {
            bypass: AtomicBool::new(true),
            accept_edits: AtomicBool::new(false),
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
        self.bypass.store(on, Ordering::SeqCst);
    }

    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }

    fn set_accept_edits(&self, on: bool) {
        self.accept_edits.store(on, Ordering::SeqCst);
    }

    fn accept_edits(&self) -> bool {
        self.accept_edits.load(Ordering::SeqCst)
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
            source_agent_path: None,
            source_session_id: None,
            call_id: "bash-1".into(),
            summary: "Run command".into(),
            display: Some(crate::ToolDisplayData::Execute(crate::ExecuteDisplay {
                command: command.clone(),
                task_id: None,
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
            source_agent_path: None,
            source_session_id: None,
            call_id: "edit-1".into(),
            summary: "a.txt".into(),
            display: Some(crate::ToolDisplayData::Edit(crate::EditDisplay {
                path: "a.txt".into(),
                kind: crate::EditKind::Update,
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
        legacy
            .request_preview("search_replace", &preview, None)
            .await;
        assert_eq!(
            *legacy.0.lock().unwrap(),
            "a.txt\n--- a.txt\n+++ a.txt\n@@ -1,1 +1,1 @@\n-old\n+new\n"
        );
    }
}
