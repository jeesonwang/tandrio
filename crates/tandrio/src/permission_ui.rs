use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use tools::permission::PermissionModeFlags;
use tools::{
    ApprovalReply, OnceApprovalBinding, OnceApprovalReceipt, OnceApprovalReply,
    OnceApprovalRequest, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview,
};

pub struct PermissionAsk {
    pub(crate) prompt_id: uuid::Uuid,
    pub name: String,
    pub summary: String,
    pub preview: Option<PermissionPreview>,
    pub grant: Option<PermissionGrant>,
    pub reply: PermissionAskReply,
}

pub enum PermissionAskReply {
    Standard(oneshot::Sender<ApprovalReply<PermissionDecision>>),
    Once {
        binding: OnceApprovalBinding,
        reply: oneshot::Sender<ApprovalReply<OnceApprovalReply>>,
    },
}

impl PermissionAskReply {
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Standard(reply) => reply.is_closed(),
            Self::Once { reply, .. } => reply.is_closed(),
        }
    }
}

impl PermissionAsk {
    pub fn is_once(&self) -> bool {
        matches!(self.reply, PermissionAskReply::Once { .. })
    }

    pub(crate) fn allows_reusable(&self) -> bool {
        !self.is_once()
            && self.grant.is_some()
            && self
                .preview
                .as_ref()
                .is_none_or(|preview| preview.requirement.allows_reusable())
    }

    pub fn respond_once(self, approved: bool) {
        if let PermissionAskReply::Once { binding, reply } = self.reply {
            let outcome = if approved {
                OnceApprovalReply::Confirmed(OnceApprovalReceipt::for_binding(&binding))
            } else {
                OnceApprovalReply::Denied
            };
            let _ = reply.send(ApprovalReply::Decision(outcome));
        }
    }

    pub fn respond_standard(self, decision: PermissionDecision) -> Result<(), PermissionDecision> {
        if decision == PermissionDecision::AllowSession && !self.allows_reusable() {
            return Err(decision);
        }
        match self.reply {
            PermissionAskReply::Standard(reply) => reply
                .send(ApprovalReply::Decision(decision))
                .map_err(|_| decision),
            PermissionAskReply::Once { .. } => Err(decision),
        }
    }

    pub fn cancel(self) {
        match self.reply {
            PermissionAskReply::Standard(reply) => {
                let _ = reply.send(ApprovalReply::Decision(PermissionDecision::Cancelled));
            }
            PermissionAskReply::Once { reply, .. } => {
                let _ = reply.send(ApprovalReply::Decision(OnceApprovalReply::Cancelled));
            }
        }
    }

    /// Returns whether this permission prompt belongs to an active model turn.
    pub fn has_active_turn(&self) -> bool {
        self.preview
            .as_ref()
            .and_then(|preview| preview.execution_owner.as_ref())
            .is_some_and(|owner| {
                !owner.session_id.trim().is_empty()
                    && owner
                        .executor_id
                        .as_deref()
                        .is_some_and(|id| !id.trim().is_empty())
                    && owner
                        .turn_id
                        .as_deref()
                        .is_some_and(|turn_id| !turn_id.trim().is_empty())
            })
    }

    /// Denies the prompt while attaching follow-up user guidance for the next turn.
    /// Returns `false` if the text is blank, the request has no active turn owner, or
    /// the underlying channel is already closed.
    pub fn respond_with_guidance(self, text: String) -> bool {
        if text.trim().is_empty() || !self.has_active_turn() {
            return false;
        }
        match self.reply {
            PermissionAskReply::Standard(reply) => {
                reply.send(ApprovalReply::DenyWithGuidance(text)).is_ok()
            }
            PermissionAskReply::Once { reply, .. } => {
                reply.send(ApprovalReply::DenyWithGuidance(text)).is_ok()
            }
        }
    }

    pub fn display_name(&self) -> String {
        match &self.grant {
            Some(PermissionGrant::McpTool { server, tool, .. }) => {
                format!("{server} / {tool}")
            }
            _ => self.name.clone(),
        }
    }

    pub fn source_agent_path(&self) -> Option<&str> {
        self.preview
            .as_ref()
            .and_then(|preview| preview.source_agent_path.as_deref())
    }

    pub fn source_session_id(&self) -> Option<&str> {
        self.preview
            .as_ref()
            .and_then(|preview| preview.source_session_id.as_deref())
    }

    pub fn is_child_ask(&self) -> bool {
        self.preview.as_ref().is_some_and(|preview| {
            preview.source_session_id.is_some()
                || preview.source_agent_path.is_some()
                || preview.source_agent_id.is_some()
        })
    }

    pub fn is_root_ask(&self) -> bool {
        !self.is_child_ask()
    }

    pub fn matches_session(&self, session_id: &str, agent_path: Option<&str>) -> bool {
        let Some(preview) = self.preview.as_ref() else {
            return false;
        };
        if let Some(source_sid) = preview.source_session_id.as_deref() {
            return source_sid == session_id;
        }
        agent_path.is_some_and(|path| {
            preview.source_agent_path.as_deref() == Some(path)
                || preview.source_agent_id.as_deref() == Some(path)
        }) || preview.source_agent_id.as_deref() == Some(session_id)
    }

    pub fn matches_agent_key(&self, key: &str) -> bool {
        let Some(preview) = self.preview.as_ref() else {
            return false;
        };
        preview.source_session_id.as_deref() == Some(key)
            || preview.source_agent_path.as_deref() == Some(key)
            || preview.source_agent_id.as_deref() == Some(key)
    }
}

impl fmt::Debug for PermissionAsk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PermissionAsk")
            .field("name", &self.name)
            .field("summary", &self.summary)
            .field("grant", &self.grant)
            .finish_non_exhaustive()
    }
}

pub struct InteractivePermission {
    presented: Mutex<Option<uuid::Uuid>>,
    guidance_prompt: Mutex<Option<uuid::Uuid>>,
    mode_state: PermissionModeFlags,
    grants: Mutex<HashSet<PermissionGrant>>,
    asks: mpsc::UnboundedSender<PermissionAsk>,
}

impl InteractivePermission {
    pub fn pair() -> (Arc<Self>, mpsc::UnboundedReceiver<PermissionAsk>) {
        let (asks, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                presented: Mutex::new(None),
                guidance_prompt: Mutex::new(None),
                mode_state: PermissionModeFlags::new_default(),
                grants: Mutex::new(HashSet::new()),
                asks,
            }),
            rx,
        )
    }

    /// Capture a line when the user enters it, before enqueueing it to a session.
    /// This binds permission answers to the presented prompt. A raw
    /// [`crate::InputEvent::Line`] has no prompt identity and cannot answer a permission ask.
    pub fn capture_line(&self, line: impl Into<String>) -> crate::InputEvent {
        let line = line.into();
        match self.presented_prompt() {
            Some(prompt_id) => crate::InputEvent::PermissionLine { prompt_id, line },
            None => crate::InputEvent::Line(line),
        }
    }

    pub(crate) fn presented_prompt(&self) -> Option<uuid::Uuid> {
        *self.presented.lock().expect("presented permission")
    }

    pub(crate) fn set_presented_prompt(&self, id: Option<uuid::Uuid>) {
        *self.presented.lock().expect("presented permission") = id;
        let mut guidance = self.guidance_prompt.lock().expect("guidance permission");
        if guidance.is_some() && *guidance != id {
            *guidance = None;
        }
    }

    pub(crate) fn guidance_prompt(&self) -> Option<uuid::Uuid> {
        *self.guidance_prompt.lock().expect("guidance permission")
    }

    pub(crate) fn set_guidance_prompt(&self, id: Option<uuid::Uuid>) {
        *self.guidance_prompt.lock().expect("guidance permission") = id;
    }

    pub fn set_bypass(&self, on: bool) {
        self.mode_state.set_bypass(on);
    }

    pub fn bypass(&self) -> bool {
        self.mode_state.bypass()
    }

    pub fn set_accept_edits(&self, on: bool) {
        self.mode_state.set_accept_edits(on);
    }

    pub fn accept_edits(&self) -> bool {
        self.mode_state.accept_edits()
    }

    pub fn set_auto_approve(&self, on: bool) {
        self.mode_state.set_auto_approve(on);
    }

    pub fn auto_approve(&self) -> bool {
        self.mode_state.auto_approve()
    }

    pub fn apply_flags(&self, bypass: bool, accept_edits: bool, auto_approve: bool) {
        self.mode_state
            .apply_flags(bypass, accept_edits, auto_approve);
    }

    pub fn grant(&self, grant: PermissionGrant) {
        self.grants.lock().expect("permission grants").insert(grant);
    }

    pub fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("permission grants")
            .contains(grant)
    }

    pub fn scoped_for_session(self: &Arc<Self>) -> Arc<dyn PermissionHandle> {
        Arc::new(SessionScopedPermission {
            parent: Arc::clone(self),
            grants: Mutex::new(HashSet::new()),
        })
    }

    pub async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        <Self as PermissionHandle>::request(self, name, summary, grant).await
    }
}

struct SessionScopedPermission {
    parent: Arc<InteractivePermission>,
    grants: Mutex<HashSet<PermissionGrant>>,
}

#[async_trait]
impl PermissionHandle for SessionScopedPermission {
    fn supports_auto_recovery(&self) -> bool {
        true
    }

    fn mode_snapshot(&self) -> Option<(tools::permission::AtomicModeState, u64)> {
        Some(self.parent.mode_state.snapshot())
    }

    async fn request_once(&self, request: &OnceApprovalRequest) -> OnceApprovalReply {
        self.parent.send_once(request).await
    }

    async fn request_once_reply(
        &self,
        request: &OnceApprovalRequest,
    ) -> ApprovalReply<OnceApprovalReply> {
        self.parent.send_once_reply(request).await
    }

    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.parent.send_request(name, summary, None, grant).await
    }

    async fn request_preview(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.parent
            .send_request(name, &preview.summary, Some(preview.clone()), grant)
            .await
    }

    async fn request_preview_reply(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> ApprovalReply<PermissionDecision> {
        self.parent
            .send_request_reply(name, &preview.summary, Some(preview.clone()), grant)
            .await
    }

    fn set_bypass(&self, on: bool) {
        self.parent.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.parent.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.parent.set_accept_edits(on);
    }

    fn accept_edits(&self) -> bool {
        self.parent.accept_edits()
    }

    fn set_auto_approve(&self, on: bool) {
        self.parent.set_auto_approve(on);
    }

    fn auto_approve(&self) -> bool {
        self.parent.auto_approve()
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

#[async_trait]
impl PermissionHandle for InteractivePermission {
    fn supports_auto_recovery(&self) -> bool {
        true
    }

    fn mode_snapshot(&self) -> Option<(tools::permission::AtomicModeState, u64)> {
        Some(self.mode_state.snapshot())
    }

    async fn request_once(&self, request: &OnceApprovalRequest) -> OnceApprovalReply {
        self.send_once(request).await
    }

    async fn request_once_reply(
        &self,
        request: &OnceApprovalRequest,
    ) -> ApprovalReply<OnceApprovalReply> {
        self.send_once_reply(request).await
    }

    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.send_request(name, summary, None, grant).await
    }

    async fn request_preview(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.send_request(name, &preview.summary, Some(preview.clone()), grant)
            .await
    }

    async fn request_preview_reply(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> ApprovalReply<PermissionDecision> {
        self.send_request_reply(name, &preview.summary, Some(preview.clone()), grant)
            .await
    }

    fn set_bypass(&self, on: bool) {
        InteractivePermission::set_bypass(self, on);
    }

    fn bypass(&self) -> bool {
        InteractivePermission::bypass(self)
    }

    fn set_accept_edits(&self, on: bool) {
        InteractivePermission::set_accept_edits(self, on);
    }

    fn accept_edits(&self) -> bool {
        InteractivePermission::accept_edits(self)
    }

    fn set_auto_approve(&self, on: bool) {
        InteractivePermission::set_auto_approve(self, on);
    }

    fn auto_approve(&self) -> bool {
        InteractivePermission::auto_approve(self)
    }

    fn grant(&self, grant: PermissionGrant) {
        InteractivePermission::grant(self, grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        InteractivePermission::is_granted(self, grant)
    }
}

impl InteractivePermission {
    async fn send_once_reply(
        &self,
        request: &OnceApprovalRequest,
    ) -> ApprovalReply<OnceApprovalReply> {
        let Some(preview) = request.host_preview() else {
            return ApprovalReply::Decision(OnceApprovalReply::Denied);
        };
        let (reply, rx) = oneshot::channel();
        let ask = PermissionAsk {
            prompt_id: uuid::Uuid::now_v7(),
            name: request.tool_name.clone(),
            summary: preview.summary.clone(),
            preview: Some(preview),
            grant: None,
            reply: PermissionAskReply::Once {
                binding: request.binding.clone(),
                reply,
            },
        };
        if self.asks.send(ask).is_err() {
            return ApprovalReply::Decision(OnceApprovalReply::Unavailable);
        }
        rx.await
            .unwrap_or(ApprovalReply::Decision(OnceApprovalReply::Cancelled))
    }

    async fn send_once(&self, request: &OnceApprovalRequest) -> OnceApprovalReply {
        match self.send_once_reply(request).await {
            ApprovalReply::Decision(reply) => reply,
            ApprovalReply::DenyWithGuidance(_) => OnceApprovalReply::Denied,
        }
    }

    async fn send_request_reply(
        &self,
        name: &str,
        summary: &str,
        preview: Option<PermissionPreview>,
        grant: Option<PermissionGrant>,
    ) -> ApprovalReply<PermissionDecision> {
        let (reply, rx) = oneshot::channel();
        if self
            .asks
            .send(PermissionAsk {
                prompt_id: uuid::Uuid::now_v7(),
                name: name.to_string(),
                summary: summary.to_string(),
                preview,
                grant,
                reply: PermissionAskReply::Standard(reply),
            })
            .is_err()
        {
            return ApprovalReply::Decision(PermissionDecision::Cancelled);
        }
        rx.await
            .unwrap_or(ApprovalReply::Decision(PermissionDecision::Cancelled))
    }

    async fn send_request(
        &self,
        name: &str,
        summary: &str,
        preview: Option<PermissionPreview>,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        match self.send_request_reply(name, summary, preview, grant).await {
            ApprovalReply::Decision(decision) => decision,
            ApprovalReply::DenyWithGuidance(_) => PermissionDecision::Deny,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::PermissionGrant;

    #[test]
    fn mcp_permission_ask_displays_server_and_tool_without_fingerprint() {
        let (reply, _rx) = oneshot::channel();
        let ask = PermissionAsk {
            prompt_id: uuid::Uuid::now_v7(),
            name: "docs__search".into(),
            summary: "q".into(),
            preview: None,
            grant: Some(PermissionGrant::McpTool {
                server: "docs".into(),
                tool: "search".into(),
                config_fingerprint: "secret-fingerprint".into(),
            }),
            reply: PermissionAskReply::Standard(reply),
        };
        assert_eq!(ask.display_name(), "docs / search");
        let debug = format!("{ask:?}");
        assert!(!debug.contains("secret-fingerprint"), "{debug}");
    }

    #[tokio::test]
    async fn permission_late_reply_cannot_confirm_a_new_request_with_the_same_call_id() {
        let (host, mut asks) = InteractivePermission::pair();
        let owner = protocol::ExecutionOwner {
            session_id: "session".into(),
            executor_id: None,
            turn_id: Some("turn".into()),
        };
        let mut preview = PermissionPreview::new("call", "echo");
        preview.execution_owner = Some(owner.clone());
        let mut request = OnceApprovalRequest {
            tool_name: "bash".into(),
            binding: OnceApprovalBinding::new(owner.clone(), "call", [17; 32]),
            preview,
            reason: tools::OnceApprovalReason::Unverifiable(
                tools::ShellAnalysisIssue::UnknownCommand,
            ),
        };
        let mut abandoned = Box::pin(host.request_once(&request));
        let stale = tokio::select! { ask = asks.recv() => ask.unwrap(), _ = &mut abandoned => panic!("expected prompt") };
        drop(abandoned);
        request.binding = OnceApprovalBinding::new(owner, "call", [17; 32]);
        let mut pending = Box::pin(host.request_once(&request));
        let current = tokio::select! { ask = asks.recv() => ask.unwrap(), _ = &mut pending => panic!("expected prompt") };
        assert!(stale.reply.is_closed());
        stale.respond_once(true);
        current.cancel();
        assert!(matches!(pending.await, OnceApprovalReply::Cancelled));
    }

    #[test]
    fn scoped_for_session_isolates_grants_while_sharing_modes() {
        let (perm, _rx) = InteractivePermission::pair();
        let first = perm.scoped_for_session();
        let second = perm.scoped_for_session();
        let grant = PermissionGrant::Command {
            command: "echo hi".into(),
        };

        first.grant(grant.clone());
        assert!(first.is_granted(&grant));
        assert!(!second.is_granted(&grant));
        assert!(!perm.is_granted(&grant));

        first.set_bypass(true);
        assert!(perm.bypass());
        assert!(second.bypass());

        perm.set_accept_edits(true);
        assert!(first.accept_edits());
        assert!(second.accept_edits());
        assert!(!perm.bypass());
        assert!(!perm.auto_approve());

        first.set_auto_approve(true);
        assert!(perm.auto_approve());
        assert!(second.auto_approve());
        assert!(!perm.bypass());
        assert!(!perm.accept_edits());
    }

    #[tokio::test]
    async fn guidance_standard_and_once_replies_consume_oneshots_and_track_active_turn() {
        let (perm, mut asks) = InteractivePermission::pair();
        let scoped = perm.scoped_for_session();

        let owner = protocol::ExecutionOwner {
            session_id: "sess-ui".into(),
            executor_id: Some("sess-ui".into()),
            turn_id: Some("turn-ui".into()),
        };
        let mut active_preview = PermissionPreview::new("call-1", "write a.txt");
        active_preview.execution_owner = Some(owner.clone());
        let plain_preview = PermissionPreview::new("call-2", "write b.txt");
        let grant = PermissionGrant::Path {
            tool: "write_file".into(),
            path: "/tmp/a.txt".into(),
        };

        // 1. Plain `request` has no active turn; active `execution_owner` preview has active turn.
        let mut req_fut = Box::pin(perm.request("load_skill", "Read skill", None));
        let ask_no_preview = tokio::select! {
            ask = asks.recv() => ask.expect("ask without preview"),
            _ = &mut req_fut => panic!("expected ask"),
        };
        assert!(!ask_no_preview.has_active_turn());
        ask_no_preview.cancel();
        assert_eq!(req_fut.await, PermissionDecision::Cancelled);

        // 2. InteractivePermission `request_preview_reply` carries DenyWithGuidance and tracks active turn.
        let mut preview_fut = Box::pin(perm.request_preview_reply(
            "write_file",
            &active_preview,
            Some(grant.clone()),
        ));
        let ask = tokio::select! {
            ask = asks.recv() => ask.expect("preview ask"),
            _ = &mut preview_fut => panic!("expected ask"),
        };
        assert!(ask.has_active_turn());
        assert!(ask.respond_with_guidance("use grep instead".into()));
        assert_eq!(
            preview_fut.await,
            tools::ApprovalReply::DenyWithGuidance("use grep instead".into())
        );
        assert!(!perm.is_granted(&grant));

        // 3. SessionScopedPermission shares send pipeline and supports `request_once_reply` guidance.
        let once_req = OnceApprovalRequest {
            tool_name: "write_file".into(),
            binding: OnceApprovalBinding::new(owner.clone(), "call-1", [9; 32]),
            preview: active_preview.clone(),
            reason: tools::OnceApprovalReason::UntrustedWorkspace,
        };
        let mut once_fut = Box::pin(scoped.request_once_reply(&once_req));
        let once_ask = tokio::select! {
            ask = asks.recv() => ask.expect("once ask"),
            _ = &mut once_fut => panic!("expected once ask"),
        };
        assert!(once_ask.is_once());
        assert!(once_ask.has_active_turn());
        assert!(once_ask.respond_with_guidance("explain why first".into()));
        assert!(matches!(
            once_fut.await,
            tools::ApprovalReply::DenyWithGuidance(ref msg) if msg == "explain why first"
        ));

        // 4. Plain preview without execution_owner reports `has_active_turn() == false`; blank guidance returns false.
        let mut plain_fut =
            Box::pin(scoped.request_preview_reply("write_file", &plain_preview, None));
        let plain_ask = tokio::select! {
            ask = asks.recv() => ask.expect("plain ask"),
            _ = &mut plain_fut => panic!("expected plain ask"),
        };
        assert!(!plain_ask.has_active_turn());
        assert!(!plain_ask.respond_with_guidance("   \t\n".into()));
        assert!(!matches!(
            plain_fut.await,
            tools::ApprovalReply::DenyWithGuidance(_)
        ));

        // 5. Abandoned ask returns false from `respond_with_guidance`.
        let mut abandoned_fut =
            Box::pin(perm.request_preview_reply("write_file", &active_preview, None));
        let stale_ask = tokio::select! {
            ask = asks.recv() => ask.expect("abandoned ask"),
            _ = &mut abandoned_fut => panic!("expected abandoned ask"),
        };
        drop(abandoned_fut);
        assert!(!stale_ask.respond_with_guidance("too late".into()));
    }

    #[test]
    fn allows_reusable_and_active_turn_require_grant_and_full_owner() {
        let (reply, _rx) = oneshot::channel();
        let mut preview = tools::PermissionPreview::new("c1", "echo hi");
        preview.execution_owner = Some(protocol::ExecutionOwner {
            session_id: "sess".into(),
            turn_id: Some("turn".into()),
            executor_id: Some("   ".into()),
        });
        let ask = PermissionAsk {
            prompt_id: uuid::Uuid::now_v7(),
            name: "bash".into(),
            summary: "echo hi".into(),
            preview: Some(preview.clone()),
            grant: None,
            reply: PermissionAskReply::Standard(reply),
        };
        assert!(!ask.allows_reusable());
        assert!(!ask.has_active_turn());
        assert!(!ask.respond_with_guidance("try again".into()));

        let (reply2, _rx2) = oneshot::channel();
        preview.execution_owner = Some(protocol::ExecutionOwner {
            session_id: "sess".into(),
            turn_id: Some("turn".into()),
            executor_id: Some("root".into()),
        });
        let ask2 = PermissionAsk {
            prompt_id: uuid::Uuid::now_v7(),
            name: "bash".into(),
            summary: "echo hi".into(),
            preview: Some(preview),
            grant: Some(PermissionGrant::Command {
                command: "echo hi".into(),
            }),
            reply: PermissionAskReply::Standard(reply2),
        };
        assert!(ask2.allows_reusable());
        assert!(ask2.has_active_turn());
    }
}
