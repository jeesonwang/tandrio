use std::sync::Arc;

use async_trait::async_trait;
use tools::{PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview};

/// Forwards permission reads and mode changes to the parent handler.
/// Startup does not call the mode setters. The child id is attached to each ask.
pub struct ChildPermissionHandle {
    inner: Arc<dyn PermissionHandle>,
    agent_id: String,
}

impl ChildPermissionHandle {
    pub fn new(inner: Arc<dyn PermissionHandle>, agent_id: String) -> Self {
        Self { inner, agent_id }
    }

    fn attributed(&self, summary: &str) -> String {
        if summary.contains(&self.agent_id) {
            summary.to_string()
        } else {
            format!("{summary} (subagent {})", self.agent_id)
        }
    }

    fn attributed_preview(&self, preview: &PermissionPreview) -> PermissionPreview {
        let mut owned = preview.clone();
        owned.summary = self.attributed(&owned.summary);
        owned.source_agent_id = Some(self.agent_id.clone());
        owned
    }
}

#[async_trait]
impl PermissionHandle for ChildPermissionHandle {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let preview = PermissionPreview {
            call_id: String::new(),
            summary: summary.to_string(),
            display: None,
            source_agent_id: None,
        };
        self.request_preview(name, &preview, grant).await
    }

    async fn request_preview(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let preview = self.attributed_preview(preview);
        self.inner.request_preview(name, &preview, grant).await
    }

    fn set_bypass(&self, on: bool) {
        self.inner.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.inner.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.inner.set_accept_edits(on);
    }

    fn accept_edits(&self) -> bool {
        self.inner.accept_edits()
    }

    fn grant(&self, grant: PermissionGrant) {
        self.inner.grant(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }
}
