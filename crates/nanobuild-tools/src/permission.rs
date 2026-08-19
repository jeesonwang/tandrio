use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::paths::resolve_path;

pub const AUTO_ALLOW_TOOLS: &[&str] = &["read_file", "list_dir", "grep", "await_bash"];

pub fn is_auto_allow(name: &str) -> bool {
    AUTO_ALLOW_TOOLS.contains(&name)
}

pub fn is_edit_tool(name: &str) -> bool {
    matches!(name, "write_file" | "search_replace")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PermissionGrant {
    Path { tool: String, path: String },
    Command { command: String },
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum GrantKey {
    Path { tool: String, path: String },
    Command { command: String },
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
        }
    }
}

pub fn grant_for(cwd: &Path, name: &str, args: &serde_json::Value) -> Option<PermissionGrant> {
    match name {
        "write_file" => args
            .get("path")
            .and_then(|value| value.as_str())
            .map(|raw| path_grant(cwd, "write_file", raw)),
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

fn path_grant(cwd: &Path, tool: &str, raw: &str) -> PermissionGrant {
    PermissionGrant::Path {
        tool: tool.to_string(),
        path: normalize_path(resolve_path(cwd, raw))
            .to_string_lossy()
            .into_owned(),
    }
}

fn normalize_path(path: PathBuf) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    let mut rest = Vec::new();
    let mut cursor = path.as_path();
    loop {
        match cursor.file_name() {
            Some(name) => {
                rest.push(name.to_os_string());
                match cursor.parent() {
                    Some(parent) => {
                        if let Ok(canon) = parent.canonicalize() {
                            let mut out = canon;
                            for part in rest.iter().rev() {
                                out.push(part);
                            }
                            return out;
                        }
                        cursor = parent;
                    }
                    None => break,
                }
            }
            None => break,
        }
    }
    path
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Deny,
    Cancelled,
}

#[async_trait]
pub trait PermissionHandle: Send + Sync {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision;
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
