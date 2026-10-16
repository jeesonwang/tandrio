use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use protocol::ExecutionOwner;
use tokio_util::sync::CancellationToken;
use tools::permission::{with_source, ApprovalScope};
use tools::{PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview};

/// Forwards asks to the root handler and keeps the preflight execution owner.
/// Bypass and accept-edits are copied at creation and are not live parent flags.
pub struct ChildPermissionHandle {
    inner: Arc<dyn PermissionHandle>,
    agent_id: String,
    bypass: AtomicBool,
    accept_edits: AtomicBool,
}

impl ChildPermissionHandle {
    pub fn new(inner: Arc<dyn PermissionHandle>, agent_id: String) -> Self {
        Self {
            bypass: AtomicBool::new(inner.bypass()),
            accept_edits: AtomicBool::new(inner.accept_edits()),
            inner,
            agent_id,
        }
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
            execution_owner: None,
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
        self.inner.grant(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }

    fn remembered_decision(&self, scope: &ApprovalScope) -> Option<PermissionDecision> {
        self.inner
            .remembered_decision(&with_source(scope, &self.agent_id))
    }

    fn remember_decision(&self, scope: &ApprovalScope, decision: PermissionDecision) {
        self.inner
            .remember_decision(&with_source(scope, &self.agent_id), decision);
    }

    fn bind_turn(&self, owner: &ExecutionOwner, generation: u64, cancel: &CancellationToken) {
        self.inner.bind_turn(owner, generation, cancel);
    }

    fn clear_turn(&self, owner: &ExecutionOwner, generation: u64) {
        self.inner.clear_turn(owner, generation);
    }
}
