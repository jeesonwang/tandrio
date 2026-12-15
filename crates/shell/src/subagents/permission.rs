use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use protocol::ExecutionOwner;
use tokio_util::sync::CancellationToken;
use tools::permission::{with_source, ApprovalScope};
use tools::{PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview};

struct PermissionWaitGuard {
    counter: Option<Arc<AtomicUsize>>,
    on_waiting_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl PermissionWaitGuard {
    fn new(
        counter: Option<Arc<AtomicUsize>>,
        on_waiting_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        if let Some(ref counter) = counter {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                if let Some(ref notify) = on_waiting_change {
                    notify();
                }
            }
        }
        Self {
            counter,
            on_waiting_change,
        }
    }
}

impl Drop for PermissionWaitGuard {
    fn drop(&mut self) {
        if let Some(ref counter) = self.counter {
            if counter.fetch_sub(1, Ordering::SeqCst) == 1 {
                if let Some(ref notify) = self.on_waiting_change {
                    notify();
                }
            }
        }
    }
}

/// Scoped permission wrapper for child agents.
///
/// Session grants (`AllowSession`) stay isolated to this child's local `grants` set,
/// mode setters (`set_bypass`, `set_accept_edits`, `set_auto_approve`) are no-ops so
/// children cannot mutate the root, while `bypass`/`accept_edits`/`auto_approve` reads
/// delegate live from `inner`.
pub struct ChildPermissionHandle {
    inner: Arc<dyn PermissionHandle>,
    agent_path: String,
    session_id: String,
    waiting_counter: Option<Arc<AtomicUsize>>,
    on_waiting_change: Option<Arc<dyn Fn() + Send + Sync>>,
    grants: Mutex<HashSet<PermissionGrant>>,
    child_committed: tokio::sync::watch::Sender<bool>,
}

impl ChildPermissionHandle {
    pub fn new(
        inner: Arc<dyn PermissionHandle>,
        agent_path: String,
        session_id: String,
        waiting_counter: Option<Arc<AtomicUsize>>,
    ) -> Self {
        Self {
            inner,
            agent_path,
            session_id,
            waiting_counter,
            on_waiting_change: None,
            grants: Mutex::new(HashSet::new()),
            child_committed: tokio::sync::watch::channel(true).0,
        }
    }

    pub fn with_waiting_notifier(mut self, notifier: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_waiting_change = Some(notifier);
        self
    }

    fn attributed(&self, summary: &str) -> String {
        if summary.contains(&self.agent_path) {
            summary.to_string()
        } else {
            format!("{summary} (subagent {})", self.agent_path)
        }
    }

    fn attributed_preview(&self, preview: &PermissionPreview) -> PermissionPreview {
        let mut owned = preview.clone();
        owned.summary = self.attributed(&owned.summary);
        owned.source_agent_id = Some(self.session_id.clone());
        owned.source_agent_path = Some(self.agent_path.clone());
        owned.source_session_id = Some(self.session_id.clone());
        owned
    }
}

#[async_trait]
impl PermissionHandle for ChildPermissionHandle {
    fn supports_auto_recovery(&self) -> bool {
        self.inner.supports_auto_recovery()
    }

    fn mode_snapshot(&self) -> Option<(tools::permission::AtomicModeState, u64)> {
        self.inner.mode_snapshot()
    }

    async fn request_once(&self, request: &tools::OnceApprovalRequest) -> tools::OnceApprovalReply {
        if !self.wait_child_publication().await {
            return tools::OnceApprovalReply::Cancelled;
        }
        let request = tools::OnceApprovalRequest {
            preview: self.attributed_preview(&request.preview),
            ..request.clone()
        };
        let _guard =
            PermissionWaitGuard::new(self.waiting_counter.clone(), self.on_waiting_change.clone());
        self.inner.request_once(&request).await
    }

    async fn request_once_reply(
        &self,
        request: &tools::OnceApprovalRequest,
    ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
        if !self.wait_child_publication().await {
            return tools::ApprovalReply::Decision(tools::OnceApprovalReply::Cancelled);
        }
        let request = tools::OnceApprovalRequest {
            preview: self.attributed_preview(&request.preview),
            ..request.clone()
        };
        let _guard =
            PermissionWaitGuard::new(self.waiting_counter.clone(), self.on_waiting_change.clone());
        self.inner.request_once_reply(&request).await
    }

    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let preview = PermissionPreview::new("", summary);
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
        let decision = {
            let _guard = PermissionWaitGuard::new(
                self.waiting_counter.clone(),
                self.on_waiting_change.clone(),
            );
            self.inner
                .request_preview(name, &preview, grant.clone())
                .await
        };
        match decision {
            PermissionDecision::AllowSession => {
                if let Some(grant) = grant {
                    self.grant(grant);
                }
                PermissionDecision::Allow
            }
            other => other,
        }
    }

    async fn request_preview_reply(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> tools::ApprovalReply<PermissionDecision> {
        if !self.wait_child_publication().await {
            return tools::ApprovalReply::Decision(PermissionDecision::Cancelled);
        }
        let preview = self.attributed_preview(preview);
        let _guard =
            PermissionWaitGuard::new(self.waiting_counter.clone(), self.on_waiting_change.clone());
        self.inner
            .request_preview_reply(name, &preview, grant)
            .await
    }

    fn set_bypass(&self, _on: bool) {}

    fn bypass(&self) -> bool {
        self.inner.bypass()
    }

    fn set_accept_edits(&self, _on: bool) {}

    fn accept_edits(&self) -> bool {
        self.inner.accept_edits()
    }

    fn set_auto_approve(&self, _on: bool) {}

    fn auto_approve(&self) -> bool {
        self.inner.auto_approve()
    }

    fn grant(&self, grant: PermissionGrant) {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(grant)
    }

    fn remembered_decision(&self, scope: &ApprovalScope) -> Option<PermissionDecision> {
        self.inner
            .remembered_decision(&with_source(scope, &self.session_id))
    }

    fn remember_decision(&self, scope: &ApprovalScope, decision: PermissionDecision) {
        self.inner
            .remember_decision(&with_source(scope, &self.session_id), decision);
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

    #[cfg(feature = "test-support")]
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
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tokio::sync::Notify;
    use tools::{PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview};

    use super::{ChildPermissionHandle, PermissionWaitGuard};

    struct ScriptedSessionDecisionPerm {
        decision: PermissionDecision,
        bypass: AtomicBool,
        accept_edits: AtomicBool,
        auto_approve: AtomicBool,
        bypass_sets: AtomicUsize,
        accept_sets: AtomicUsize,
        auto_sets: AtomicUsize,
        grants: Mutex<Vec<PermissionGrant>>,
        last_preview: Mutex<Option<PermissionPreview>>,
        gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    }

    impl ScriptedSessionDecisionPerm {
        fn new(decision: PermissionDecision) -> Self {
            Self {
                decision,
                bypass: AtomicBool::new(false),
                accept_edits: AtomicBool::new(false),
                auto_approve: AtomicBool::new(false),
                bypass_sets: AtomicUsize::new(0),
                accept_sets: AtomicUsize::new(0),
                auto_sets: AtomicUsize::new(0),
                grants: Mutex::new(Vec::new()),
                last_preview: Mutex::new(None),
                gate: Mutex::new(None),
            }
        }

        fn bypass_sets(&self) -> usize {
            self.bypass_sets.load(Ordering::SeqCst)
        }

        fn accept_sets(&self) -> usize {
            self.accept_sets.load(Ordering::SeqCst)
        }

        fn auto_sets(&self) -> usize {
            self.auto_sets.load(Ordering::SeqCst)
        }

        fn with_gate(self, entered: Arc<Notify>, release: Arc<Notify>) -> Self {
            *self.gate.lock().unwrap() = Some((entered, release));
            self
        }

        fn last_preview_path(&self) -> Option<String> {
            self.last_preview
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|p| p.source_agent_path.clone())
        }

        fn last_preview_session_id(&self) -> Option<String> {
            self.last_preview
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|p| p.source_session_id.clone())
        }
    }

    #[async_trait]
    impl PermissionHandle for ScriptedSessionDecisionPerm {
        async fn request_once(
            &self,
            request: &tools::OnceApprovalRequest,
        ) -> tools::OnceApprovalReply {
            *self.last_preview.lock().unwrap() = Some(request.preview.clone());
            let gate = self.gate.lock().unwrap().clone();
            if let Some((entered, release)) = gate {
                let release_fut = release.notified();
                tokio::pin!(release_fut);
                release_fut.as_mut().enable();
                entered.notify_one();
                release_fut.await;
            }
            tools::OnceApprovalReply::Confirmed(tools::OnceApprovalReceipt::for_binding(
                &request.binding,
            ))
        }

        async fn request(
            &self,
            name: &str,
            summary: &str,
            grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.request_preview(name, &PermissionPreview::new("", summary), grant)
                .await
        }

        async fn request_preview(
            &self,
            _name: &str,
            preview: &PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            *self.last_preview.lock().unwrap() = Some(preview.clone());
            let gate = self.gate.lock().unwrap().clone();
            if let Some((entered, release)) = gate {
                let release_fut = release.notified();
                tokio::pin!(release_fut);
                release_fut.as_mut().enable();
                entered.notify_one();
                release_fut.await;
            }
            self.decision
        }

        fn set_bypass(&self, on: bool) {
            self.bypass_sets.fetch_add(1, Ordering::SeqCst);
            self.bypass.store(on, Ordering::SeqCst);
        }

        fn bypass(&self) -> bool {
            self.bypass.load(Ordering::SeqCst)
        }

        fn set_accept_edits(&self, on: bool) {
            self.accept_sets.fetch_add(1, Ordering::SeqCst);
            self.accept_edits.store(on, Ordering::SeqCst);
        }

        fn accept_edits(&self) -> bool {
            self.accept_edits.load(Ordering::SeqCst)
        }

        fn set_auto_approve(&self, on: bool) {
            self.auto_sets.fetch_add(1, Ordering::SeqCst);
            self.auto_approve.store(on, Ordering::SeqCst);
        }

        fn auto_approve(&self) -> bool {
            self.auto_approve.load(Ordering::SeqCst)
        }

        fn grant(&self, grant: PermissionGrant) {
            self.grants.lock().unwrap().push(grant);
        }

        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.grants.lock().unwrap().contains(grant)
        }
    }

    #[tokio::test]
    async fn child_once_waits_for_publication_and_forwards_the_original_owner() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let parent = Arc::new(
            ScriptedSessionDecisionPerm::new(PermissionDecision::AllowSession)
                .with_gate(entered.clone(), release.clone()),
        );
        let counter = Arc::new(AtomicUsize::new(0));
        let child = ChildPermissionHandle::new(
            parent.clone(),
            "/root/child".into(),
            "agent".into(),
            Some(counter.clone()),
        );
        let owner = protocol::ExecutionOwner {
            session_id: "native-child".into(),
            turn_id: Some("1".into()),
            executor_id: Some("executor".into()),
        };
        let binding = tools::OnceApprovalBinding::new(owner.clone(), "shared-call", [23; 32]);
        let mut preview = PermissionPreview::new("shared-call", "cargo test");
        preview.execution_owner = Some(owner.clone());
        let request = tools::OnceApprovalRequest {
            tool_name: "bash".to_owned(),
            binding: binding.clone(),
            preview,
            reason: tools::OnceApprovalReason::Unverifiable(tools::ShellAnalysisIssue::DynamicPath),
        };
        child.hold_child_permissions();
        let mut pending = Box::pin(child.request_once(&request));
        assert!(poll_fn(|cx| Poll::Ready(pending.as_mut().poll(cx)))
            .await
            .is_pending());
        assert!(parent.last_preview.lock().unwrap().is_none());
        child.release_child_permissions();
        tokio::select! { _ = entered.notified() => {}, _ = &mut pending => panic!("expected host prompt") }
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(parent.last_preview_session_id().as_deref(), Some("agent"));
        assert_eq!(parent.last_preview_path().as_deref(), Some("/root/child"));
        assert_eq!(
            parent
                .last_preview
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .execution_owner
                .as_ref(),
            Some(&owner)
        );
        drop(pending);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        release.notify_one();
        let tools::OnceApprovalReply::Confirmed(receipt) = child.request_once(&request).await
        else {
            panic!("expected host receipt")
        };
        assert!(receipt.consume(&binding));
        let grant = PermissionGrant::Command {
            command: "cargo test".into(),
        };
        assert!(!child.is_granted(&grant));
        assert!(!parent.is_granted(&grant));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn child_permission_allow_session_isolates_grants_and_tracks_waiting_counter() {
        let parent = Arc::new(ScriptedSessionDecisionPerm::new(
            PermissionDecision::AllowSession,
        ));
        let counter_a = Arc::new(AtomicUsize::new(0));
        let child_a = ChildPermissionHandle::new(
            parent.clone(),
            "/root/build".into(),
            "sess-a".into(),
            Some(counter_a.clone()),
        );
        let child_b = ChildPermissionHandle::new(
            parent.clone(),
            "/root/review".into(),
            "sess-b".into(),
            None,
        );
        let grant = PermissionGrant::Command {
            command: "cargo test".into(),
        };
        let preview = PermissionPreview::new("c1", "run cargo test");
        let decision = child_a
            .request_preview("bash", &preview, Some(grant.clone()))
            .await;
        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(counter_a.load(Ordering::SeqCst), 0);
        assert!(child_a.is_granted(&grant));
        assert!(!parent.is_granted(&grant));
        assert!(!child_b.is_granted(&grant));
        assert_eq!(parent.last_preview_path().as_deref(), Some("/root/build"));
        assert_eq!(parent.last_preview_session_id().as_deref(), Some("sess-a"));
        parent.set_bypass(true);
        assert!(child_a.bypass());
        assert!(child_b.bypass());
        parent.set_bypass(false); // Live tightening takes effect immediately.
        assert!(!child_a.bypass());
        assert!(!child_b.bypass());

        parent.set_accept_edits(true);
        assert!(child_a.accept_edits());
        assert!(child_b.accept_edits());
        parent.set_accept_edits(false);
        assert!(!child_a.accept_edits());
        assert!(!child_b.accept_edits());

        parent.set_auto_approve(true);
        assert!(child_a.auto_approve());
        assert!(child_b.auto_approve());
        parent.set_auto_approve(false);
        assert!(!child_a.auto_approve());
        assert!(!child_b.auto_approve());

        let bypass_sets_before = parent.bypass_sets();
        let accept_sets_before = parent.accept_sets();
        let auto_sets_before = parent.auto_sets();

        // Child setters must not mutate parent state or count on parent.
        child_a.set_bypass(true);
        assert!(!parent.bypass());
        assert!(!child_a.bypass());
        child_a.set_accept_edits(true);
        assert!(!parent.accept_edits());
        assert!(!child_a.accept_edits());
        child_a.set_auto_approve(true);
        assert!(!parent.auto_approve());
        assert!(!child_a.auto_approve());
        assert_eq!(parent.bypass_sets(), bypass_sets_before);
        assert_eq!(parent.accept_sets(), accept_sets_before);
        assert_eq!(parent.auto_sets(), auto_sets_before);

        // Child setters also cannot disable an active parent mode.
        parent.set_bypass(true);
        parent.set_accept_edits(true);
        parent.set_auto_approve(true);
        child_a.set_bypass(false);
        child_a.set_accept_edits(false);
        child_a.set_auto_approve(false);
        assert!(parent.bypass());
        assert!(child_a.bypass());
        assert!(parent.accept_edits());
        assert!(child_a.accept_edits());
        assert!(parent.auto_approve());
        assert!(child_a.auto_approve());
        assert_eq!(parent.bypass_sets(), bypass_sets_before + 1);
        assert_eq!(parent.accept_sets(), accept_sets_before + 1);
        assert_eq!(parent.auto_sets(), auto_sets_before + 1);
    }

    #[tokio::test]
    async fn child_permission_waiting_counter_increments_while_waiting_and_decrements_on_drop() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let parent = Arc::new(
            ScriptedSessionDecisionPerm::new(PermissionDecision::Allow)
                .with_gate(entered.clone(), release.clone()),
        );
        let counter = Arc::new(AtomicUsize::new(0));
        let child = ChildPermissionHandle::new(
            parent,
            "/root/build".into(),
            "sess-drop".into(),
            Some(counter.clone()),
        );
        let preview = PermissionPreview::new("c1", "run test");
        let handle = tokio::spawn({
            let preview = preview.clone();
            async move { child.request_preview("bash", &preview, None).await }
        });
        entered.notified().await;
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        handle.abort();
        let _ = handle.await;
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn child_permission_waiting_notifier_fires_only_on_zero_boundary() {
        let entered_one = Arc::new(Notify::new());
        let release_one = Arc::new(Notify::new());
        let parent_one = Arc::new(
            ScriptedSessionDecisionPerm::new(PermissionDecision::Allow)
                .with_gate(entered_one.clone(), release_one.clone()),
        );
        let counter = Arc::new(AtomicUsize::new(0));
        let transitions = Arc::new(AtomicUsize::new(0));
        let child = Arc::new(
            ChildPermissionHandle::new(
                parent_one,
                "/root/build".into(),
                "sess-notify".into(),
                Some(counter.clone()),
            )
            .with_waiting_notifier(Arc::new({
                let transitions = Arc::clone(&transitions);
                move || {
                    transitions.fetch_add(1, Ordering::SeqCst);
                }
            })),
        );

        let guard1 = PermissionWaitGuard::new(
            child.waiting_counter.clone(),
            child.on_waiting_change.clone(),
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(transitions.load(Ordering::SeqCst), 1);

        let guard2 = PermissionWaitGuard::new(
            child.waiting_counter.clone(),
            child.on_waiting_change.clone(),
        );
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert_eq!(transitions.load(Ordering::SeqCst), 1);

        drop(guard2);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(transitions.load(Ordering::SeqCst), 1);

        drop(guard1);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert_eq!(transitions.load(Ordering::SeqCst), 2);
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
        let child = Arc::new(ChildPermissionHandle::new(
            inner.clone(),
            "/root/child".into(),
            "child".into(),
            None,
        ));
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

    #[tokio::test]
    async fn child_permission_reply_methods_forward_guidance_and_keep_parent_clean() {
        use tools::AtomicPermission;

        struct GuidanceForwardingPerm {
            inner: AtomicPermission,
            preview_reply: Mutex<Option<tools::ApprovalReply<PermissionDecision>>>,
            once_reply: Mutex<Option<tools::ApprovalReply<tools::OnceApprovalReply>>>,
            last_preview: Mutex<Option<PermissionPreview>>,
        }

        #[async_trait]
        impl PermissionHandle for GuidanceForwardingPerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }

            async fn request_preview(
                &self,
                _name: &str,
                _preview: &PermissionPreview,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }

            async fn request_preview_reply(
                &self,
                _name: &str,
                preview: &PermissionPreview,
                _grant: Option<PermissionGrant>,
            ) -> tools::ApprovalReply<PermissionDecision> {
                *self.last_preview.lock().unwrap() = Some(preview.clone());
                self.preview_reply
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(tools::ApprovalReply::Decision(PermissionDecision::Deny))
            }

            async fn request_once_reply(
                &self,
                request: &tools::OnceApprovalRequest,
            ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
                *self.last_preview.lock().unwrap() = Some(request.preview.clone());
                self.once_reply
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(tools::ApprovalReply::Decision(
                        tools::OnceApprovalReply::Denied,
                    ))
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

        let parent = Arc::new(GuidanceForwardingPerm {
            inner: AtomicPermission::deny_by_default(),
            preview_reply: Mutex::new(Some(tools::ApprovalReply::DenyWithGuidance(
                "use read_file".into(),
            ))),
            once_reply: Mutex::new(Some(tools::ApprovalReply::DenyWithGuidance(
                "explain untrusted step".into(),
            ))),
            last_preview: Mutex::new(None),
        });
        let counter = Arc::new(AtomicUsize::new(0));
        let child = ChildPermissionHandle::new(
            parent.clone(),
            "/root/worker".into(),
            "sess-worker".into(),
            Some(counter.clone()),
        );
        let owner = protocol::ExecutionOwner {
            session_id: "sess-worker".into(),
            executor_id: Some("sess-worker".into()),
            turn_id: Some("turn-1".into()),
        };
        let grant = PermissionGrant::Path {
            tool: "write_file".into(),
            path: "/tmp/out.txt".into(),
        };
        let mut preview = PermissionPreview::new("call-1", "write out.txt");
        preview.execution_owner = Some(owner.clone());

        // 1. `request_preview_reply` forwards `DenyWithGuidance` and preserves attribution & counter.
        let reply = child
            .request_preview_reply("write_file", &preview, Some(grant.clone()))
            .await;
        assert_eq!(
            reply,
            tools::ApprovalReply::DenyWithGuidance("use read_file".into())
        );
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        let seen = parent.last_preview.lock().unwrap().take().unwrap();
        assert_eq!(seen.source_agent_path.as_deref(), Some("/root/worker"));
        assert_eq!(seen.source_session_id.as_deref(), Some("sess-worker"));
        assert_eq!(seen.execution_owner.as_ref(), Some(&owner));

        // 2. `AllowSession` from `request_preview_reply` returns verbatim without touching parent or child grants.
        *parent.preview_reply.lock().unwrap() = Some(tools::ApprovalReply::Decision(
            PermissionDecision::AllowSession,
        ));
        let allow_session_reply = child
            .request_preview_reply("write_file", &preview, Some(grant.clone()))
            .await;
        assert_eq!(
            allow_session_reply,
            tools::ApprovalReply::Decision(PermissionDecision::AllowSession)
        );
        assert!(
            !parent.is_granted(&grant),
            "AllowSession on child must never grant parent"
        );
        assert!(
            !child.is_granted(&grant),
            "ChildPermissionHandle::request_preview_reply must let execution commit grant only after checks"
        );

        // 3. `request_once_reply` forwards `DenyWithGuidance` and preserves attribution & counter.
        let once_req = tools::OnceApprovalRequest {
            tool_name: "write_file".into(),
            binding: tools::OnceApprovalBinding::new(owner.clone(), "call-1", [3; 32]),
            preview,
            reason: tools::OnceApprovalReason::UntrustedWorkspace,
        };
        let once_reply = child.request_once_reply(&once_req).await;
        assert!(matches!(
            once_reply,
            tools::ApprovalReply::DenyWithGuidance(ref msg) if msg == "explain untrusted step"
        ));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        let seen_once = parent.last_preview.lock().unwrap().take().unwrap();
        assert_eq!(seen_once.source_agent_path.as_deref(), Some("/root/worker"));
        assert_eq!(seen_once.source_session_id.as_deref(), Some("sess-worker"));
    }

    #[tokio::test]
    async fn child_permission_reply_methods_wait_for_publication_and_cancel_while_waiting() {
        use std::future::Future;
        use std::sync::atomic::AtomicBool;
        use std::task::Poll;
        use tokio::sync::Notify;

        struct GateReplyInner {
            entered: Arc<Notify>,
            release: Arc<Notify>,
            called: Arc<AtomicUsize>,
            cancel_on_release: AtomicBool,
        }

        #[async_trait]
        impl PermissionHandle for GateReplyInner {
            async fn request(
                &self,
                _: &str,
                _: &str,
                _: Option<PermissionGrant>,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }

            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &PermissionPreview,
                _grant: Option<PermissionGrant>,
            ) -> tools::ApprovalReply<PermissionDecision> {
                self.called.fetch_add(1, Ordering::SeqCst);
                let release = self.release.notified();
                tokio::pin!(release);
                release.as_mut().enable();
                self.entered.notify_one();
                release.await;
                if self.cancel_on_release.load(Ordering::SeqCst) {
                    tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
                } else {
                    tools::ApprovalReply::Decision(PermissionDecision::Allow)
                }
            }

            async fn request_once_reply(
                &self,
                request: &tools::OnceApprovalRequest,
            ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
                self.called.fetch_add(1, Ordering::SeqCst);
                let release = self.release.notified();
                tokio::pin!(release);
                release.as_mut().enable();
                self.entered.notify_one();
                release.await;
                if self.cancel_on_release.load(Ordering::SeqCst) {
                    tools::ApprovalReply::Decision(tools::OnceApprovalReply::Cancelled)
                } else {
                    tools::ApprovalReply::Decision(tools::OnceApprovalReply::Confirmed(
                        tools::OnceApprovalReceipt::for_binding(&request.binding),
                    ))
                }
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

        let called = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let inner = Arc::new(GateReplyInner {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            called: Arc::clone(&called),
            cancel_on_release: AtomicBool::new(false),
        });
        let waiter_counter = Arc::new(AtomicUsize::new(0));
        let child = Arc::new(ChildPermissionHandle::new(
            Arc::clone(&inner) as Arc<dyn PermissionHandle>,
            "/root/unpublished-reply".into(),
            "sess-unpub-reply".into(),
            Some(Arc::clone(&waiter_counter)),
        ));
        let owner = ExecutionOwner {
            session_id: "sess-unpub-reply".into(),
            executor_id: Some("sess-unpub-reply".into()),
            turn_id: Some("turn-unpub".into()),
        };

        // 1. Unpublished `request_preview_reply` and `request_once_reply` block on publication,
        // track waiting counter, and when cancelled (dropped) before publication never reach inner.
        child.hold_child_permissions();
        let preview = PermissionPreview::new("Write to `a.txt`", "write");
        let once_req = tools::OnceApprovalRequest {
            tool_name: "write_file".into(),
            binding: tools::OnceApprovalBinding::new(owner, "call-unpub", [4; 32]),
            preview: PermissionPreview::new("Write to `b.txt`", "write"),
            reason: tools::OnceApprovalReason::UntrustedWorkspace,
        };
        let mut preview_fut = Box::pin(child.request_preview_reply("write_file", &preview, None));
        let mut once_fut = Box::pin(child.request_once_reply(&once_req));
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(preview_fut.as_mut().poll(cx))).await,
            Poll::Pending
        ));
        assert!(matches!(
            std::future::poll_fn(|cx| Poll::Ready(once_fut.as_mut().poll(cx))).await,
            Poll::Pending
        ));
        assert_eq!(child.child_permission_waiters_for_test(), 2);
        assert_eq!(waiter_counter.load(Ordering::SeqCst), 0);
        assert_eq!(called.load(Ordering::SeqCst), 0);

        drop(preview_fut);
        drop(once_fut);
        assert_eq!(child.child_permission_waiters_for_test(), 0);
        assert_eq!(waiter_counter.load(Ordering::SeqCst), 0);

        // Releasing publication after cancel/drop must not deliver the abandoned asks.
        child.release_child_permissions();
        tokio::task::yield_now().await;
        assert_eq!(called.load(Ordering::SeqCst), 0);

        // 2. Published `request_preview_reply` & `request_once_reply` return Cancelled when inner
        // cancels while waiting, and decrement waiting counter cleanly.
        inner.cancel_on_release.store(true, Ordering::SeqCst);
        let child_prev_live = Arc::clone(&child);
        let preview_live_task = tokio::spawn(async move {
            child_prev_live
                .request_preview_reply("write_file", &preview, None)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .expect("published preview ask must enter inner");
        assert_eq!(waiter_counter.load(Ordering::SeqCst), 1);
        assert_eq!(called.load(Ordering::SeqCst), 1);
        release.notify_waiters();
        let preview_live_reply =
            tokio::time::timeout(std::time::Duration::from_secs(2), preview_live_task)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            preview_live_reply,
            tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
        );
        assert_eq!(waiter_counter.load(Ordering::SeqCst), 0);

        let child_once_live = Arc::clone(&child);
        let once_live_task =
            tokio::spawn(async move { child_once_live.request_once_reply(&once_req).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .expect("published once ask must enter inner");
        assert_eq!(waiter_counter.load(Ordering::SeqCst), 1);
        assert_eq!(called.load(Ordering::SeqCst), 2);
        release.notify_waiters();
        let once_live_reply =
            tokio::time::timeout(std::time::Duration::from_secs(2), once_live_task)
                .await
                .unwrap()
                .unwrap();
        assert!(matches!(
            once_live_reply,
            tools::ApprovalReply::Decision(tools::OnceApprovalReply::Cancelled)
        ));
        assert_eq!(waiter_counter.load(Ordering::SeqCst), 0);
    }
}
