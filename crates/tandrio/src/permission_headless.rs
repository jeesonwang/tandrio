use std::collections::HashSet;
use std::sync::Mutex;

use async_trait::async_trait;
use tools::permission::PermissionModeFlags;
use tools::{PermissionDecision, PermissionGrant, PermissionHandle};

pub struct HeadlessPermission {
    mode_state: PermissionModeFlags,
    grants: Mutex<HashSet<PermissionGrant>>,
}

impl HeadlessPermission {
    pub fn new(bypass: bool) -> Self {
        let mode_state = if bypass {
            PermissionModeFlags::new_bypass()
        } else {
            PermissionModeFlags::new_default()
        };
        Self {
            mode_state,
            grants: Mutex::new(HashSet::new()),
        }
    }
}

#[async_trait]
impl PermissionHandle for HeadlessPermission {
    fn mode_snapshot(&self) -> Option<(tools::permission::AtomicModeState, u64)> {
        Some(self.mode_state.snapshot())
    }

    async fn request(
        &self,
        _name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        PermissionDecision::Deny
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
