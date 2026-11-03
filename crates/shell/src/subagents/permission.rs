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
    child_committed: tokio::sync::watch::Sender<bool>,
}

impl ChildPermissionHandle {
    pub fn new(inner: Arc<dyn PermissionHandle>, agent_id: String) -> Self {
        Self {
            bypass: AtomicBool::new(inner.bypass()),
            accept_edits: AtomicBool::new(inner.accept_edits()),
            inner,
            agent_id,
            child_committed: tokio::sync::watch::channel(true).0,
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
        if !self.wait_child_publication().await {
            return PermissionDecision::Cancelled;
        }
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

    async fn wait_child_publication(&self) -> bool {
        let mut committed = self.child_committed.subscribe();
        while !*committed.borrow_and_update() {
            if committed.changed().await.is_err() {
                return false;
            }
        }
        true
    }

    fn hold_child_permissions(&self) {
        self.child_committed.send_replace(false);
    }

    fn release_child_permissions(&self) {
        self.child_committed.send_replace(true);
    }

    fn child_permission_waiters_for_test(&self) -> usize {
        self.child_committed.receiver_count()
    }

    fn bind_turn(&self, owner: &ExecutionOwner, generation: u64, cancel: &CancellationToken) {
        self.inner.bind_turn(owner, generation, cancel);
    }

    fn clear_turn(&self, owner: &ExecutionOwner, generation: u64) {
        self.inner.clear_turn(owner, generation);
    }
}

#[cfg(test)]
mod commit_tests {
    use super::*;
    use std::future::Future;
    use std::sync::atomic::AtomicUsize;
    use std::task::Poll;
    use std::time::Duration;

    struct Inner(AtomicUsize);
    #[async_trait]
    impl PermissionHandle for Inner {
        async fn request(
            &self,
            _: &str,
            _: &str,
            _: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.0.fetch_add(1, Ordering::SeqCst);
            PermissionDecision::Allow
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
    async fn child_permission_waits_for_commit_and_cancelled_waiter_cannot_ask_late() {
        let inner = Arc::new(Inner(AtomicUsize::new(0)));
        let child = Arc::new(ChildPermissionHandle::new(inner.clone(), "child".into()));
        child.hold_child_permissions();
        let mut first = Box::pin(child.request("bash", "first", None));
        let mut cancelled = Box::pin(child.request("bash", "cancelled", None));
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx))).await,
            Poll::Pending
        ));
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(cancelled.as_mut().poll(cx))).await,
            Poll::Pending
        ));
        assert_eq!(child.child_permission_waiters_for_test(), 2);
        assert_eq!(inner.0.load(Ordering::SeqCst), 0);
        drop(cancelled);
        assert_eq!(child.child_permission_waiters_for_test(), 1);
        child.release_child_permissions();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), first)
                .await
                .unwrap(),
            PermissionDecision::Allow
        );
        assert_eq!(
            inner.0.load(Ordering::SeqCst),
            1,
            "only the retained request can reach the parent"
        );
    }
}
