use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use nanobuild_tools::{PermissionDecision, PermissionGrant, PermissionHandle};

pub struct HeadlessPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<HashSet<PermissionGrant>>,
}

impl HeadlessPermission {
    pub fn new(bypass: bool) -> Self {
        Self {
            bypass: AtomicBool::new(bypass),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(HashSet::new()),
        }
    }
}

#[async_trait]
impl PermissionHandle for HeadlessPermission {
    async fn request(
        &self,
        _name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        PermissionDecision::Deny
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
        self.grants.lock().expect("permission grants").insert(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("permission grants")
            .contains(grant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unsatisfied_ask_returns_deny_not_cancelled() {
        let permission = HeadlessPermission::new(false);
        assert_eq!(
            permission.request("docs__echo", "preview", None).await,
            PermissionDecision::Deny
        );
    }
}
