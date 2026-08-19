use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

pub const AUTO_ALLOW_TOOLS: &[&str] = &["read_file", "list_dir", "grep", "await_bash"];

pub fn is_auto_allow(name: &str) -> bool {
    AUTO_ALLOW_TOOLS.contains(&name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Deny,
    Cancelled,
}

#[async_trait]
pub trait PermissionHandle: Send + Sync {
    async fn request(&self, name: &str, summary: &str) -> PermissionDecision;
    fn set_bypass(&self, on: bool);
    fn bypass(&self) -> bool;
}

#[derive(Clone, Copy)]
enum HeadlessMode {
    AlwaysAllow,
    AlwaysDeny,
}

pub struct AtomicPermission {
    bypass: AtomicBool,
    mode: HeadlessMode,
}

impl AtomicPermission {
    pub fn deny_by_default() -> Self {
        Self {
            bypass: AtomicBool::new(false),
            mode: HeadlessMode::AlwaysDeny,
        }
    }

    pub fn allow_all() -> Self {
        Self {
            bypass: AtomicBool::new(true),
            mode: HeadlessMode::AlwaysAllow,
        }
    }
}

#[async_trait]
impl PermissionHandle for AtomicPermission {
    async fn request(&self, _name: &str, _summary: &str) -> PermissionDecision {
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
}
