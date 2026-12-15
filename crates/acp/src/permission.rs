//! ACP permission prompts, scoped memory, and late-reply checks.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::{v1, v2};
use async_trait::async_trait;
use protocol::ExecutionOwner;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tools::permission::{
    access_range, approval_scope, memory_key, scope_wording, split_source, with_source,
    ApprovalScope, PermissionModeFlags,
};
use tools::{
    OnceApprovalReceipt, OnceApprovalReply, OnceApprovalRequest, PermissionDecision,
    PermissionGrant, PermissionHandle, PermissionPreview,
};

use crate::gateway::ClientPeer;
use crate::protocol::ProtocolFlavor;
use crate::resources::{reply_is_current, turn_key, LiveTurn, TurnKey};
use crate::session::SessionPermit;
use crate::transport::{ClientMethod, ConnectionId, ResourceOwner};

pub(crate) struct AcpPermission {
    permit: Arc<SessionPermit>,
    peer: ClientPeer,
    connection: ConnectionId,
    cwd: PathBuf,
    namespace: String,
    flavor: ProtocolFlavor,
    shutdown: CancellationToken,
    mode_state: PermissionModeFlags,
    grants: Mutex<HashSet<PermissionGrant>>,
    memory: Mutex<HashMap<tools::permission::PermissionMemoryKey, PermissionDecision>>,
    turns: Mutex<HashMap<TurnKey, LiveTurn>>,
}

impl AcpPermission {
    pub(crate) fn new(
        permit: Arc<SessionPermit>,
        peer: ClientPeer,
        connection: ConnectionId,
        cwd: PathBuf,
        namespace: String,
        flavor: ProtocolFlavor,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            permit,
            peer,
            connection,
            cwd,
            namespace,
            flavor,
            shutdown,
            mode_state: PermissionModeFlags::new_default(),
            grants: Mutex::new(HashSet::new()),
            memory: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
        }
    }

    async fn permission_session(
        &self,
        preview: &PermissionPreview,
        root: &str,
        once: bool,
    ) -> Option<String> {
        let projection = self.permit.subagents.lock().expect("subagents").clone();
        if once {
            if self.peer.connection_id() != self.connection {
                return None;
            }
            let crate::gateway::DirectSessionBinding::Live(registered) =
                self.peer.direct_session_binding(root)
            else {
                return None;
            };
            if !Arc::ptr_eq(&registered, &self.permit) {
                return None;
            }
            self.permit.while_live(|| ())?;
            let owner = preview.execution_owner.as_ref()?;
            turn_key(owner)?;
            if preview.source_agent_id.is_none() {
                if owner.session_id != root
                    || preview.source_session_id.is_some()
                    || preview.source_agent_path.is_some()
                {
                    return None;
                }
            } else if projection.is_none() {
                return None;
            }
        }
        let routed = match projection {
            Some(projection) => projection.permission_session(preview).await.ok()?,
            None => root.to_owned(),
        };
        if once && preview.source_agent_id.is_none() && routed != root {
            return None;
        }
        Some(routed)
    }

    async fn prompt(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
        once: bool,
    ) -> PermissionDecision {
        let resource_session = self.permit.id();
        let Some(session_id) = self
            .permission_session(preview, &resource_session, once)
            .await
        else {
            return PermissionDecision::Deny;
        };
        if session_id.is_empty() || self.shutdown.is_cancelled() {
            return PermissionDecision::Deny;
        }
        let scope = grant
            .as_ref()
            .filter(|_| preview.requirement.allows_reusable())
            .and_then(|grant| self.scope_for(name, preview, grant));
        let proved = scope.as_ref().is_some_and(|scope| self.proved(scope));
        let wording = self.wording(name, grant.as_ref());
        let call_id = wire_call_id(name, preview);
        let params = match self.flavor {
            ProtocolFlavor::V2 => v2_params(
                &self.cwd,
                name,
                &session_id,
                &wording,
                preview,
                &call_id,
                proved,
            ),
            ProtocolFlavor::V1 => v1_params(
                &self.cwd,
                name,
                &session_id,
                &wording,
                preview,
                &call_id,
                proved,
            ),
        };
        let params = match params {
            Some(params) => params,
            None => return PermissionDecision::Deny,
        };
        let tracked = preview
            .execution_owner
            .as_ref()
            .and_then(|owner| self.live(owner));
        if preview
            .execution_owner
            .as_ref()
            .and_then(turn_key)
            .is_some()
            && tracked.is_none()
        {
            return PermissionDecision::Deny;
        }
        let generation = tracked.as_ref().map(|(generation, _)| *generation);
        let turn_cancel = tracked.as_ref().map(|(_, cancel)| cancel.clone());
        let rpc_cancel = turn_cancel
            .clone()
            .map(|token| token.child_token())
            .unwrap_or_default();
        let mut cancel_on_drop = CancelOnDrop(Some(rpc_cancel.clone()));
        let owner = ResourceOwner::new(self.connection, resource_session.clone());
        let request = self.peer.request(
            ClientMethod::RequestPermission,
            params,
            owner,
            rpc_cancel.clone(),
        );
        tokio::pin!(request);
        let result = if let Some(turn_cancel) = turn_cancel {
            tokio::select! {
                biased;
                _ = turn_cancel.cancelled() => {
                    rpc_cancel.cancel();
                    return PermissionDecision::Cancelled;
                }
                _ = self.shutdown.cancelled() => {
                    rpc_cancel.cancel();
                    return PermissionDecision::Cancelled;
                }
                result = &mut request => result,
            }
        } else {
            request.await
        };
        cancel_on_drop.0.take();
        let Ok(value) = result else {
            return if rpc_cancel.is_cancelled() || self.shutdown.is_cancelled() {
                PermissionDecision::Cancelled
            } else {
                PermissionDecision::Deny
            };
        };
        if once
            && (self.permit.id() != resource_session
                || self
                    .permission_session(preview, &resource_session, true)
                    .await
                    .as_ref()
                    != Some(&session_id))
        {
            return PermissionDecision::Deny;
        }
        if preview
            .execution_owner
            .as_ref()
            .and_then(turn_key)
            .is_some()
        {
            let live = preview.execution_owner.as_ref().and_then(|owner| {
                let key = turn_key(owner)?;
                self.turns
                    .lock()
                    .expect("permission turns")
                    .get(&key)
                    .cloned()
            });
            if !reply_is_current(
                self.connection,
                self.shutdown.is_cancelled(),
                preview.execution_owner.as_ref(),
                generation,
                live.as_ref(),
            ) {
                return PermissionDecision::Deny;
            }
        }
        let decision = decision_from_reply(&value, proved);
        if proved {
            if let Some(scope) = scope {
                let option = value
                    .pointer("/outcome/optionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(remembered) = remember_option(option) {
                    if remembered == decision {
                        self.remember_decision(&scope, remembered);
                    }
                }
            }
        }
        decision
    }

    fn scope_for(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: &PermissionGrant,
    ) -> Option<ApprovalScope> {
        let owner = preview.execution_owner.as_ref()?;
        if owner.session_id.is_empty() {
            return None;
        }
        let mut scope = approval_scope(
            &owner.session_id,
            &self.cwd,
            owner.executor_id.as_deref(),
            name,
            grant.clone(),
        );
        if let Some(source) = preview.source_agent_id.as_deref() {
            scope = with_source(&scope, source);
        }
        Some(scope)
    }

    fn proved(&self, scope: &ApprovalScope) -> bool {
        let (clean, source) = split_source(scope);
        memory_key(&self.namespace, source.as_deref(), &clean).is_some()
    }

    fn wording(&self, name: &str, grant: Option<&PermissionGrant>) -> String {
        let Some(grant) = grant else {
            return name.to_string();
        };
        let scope = approval_scope("session", &self.cwd, None, name, grant.clone());
        if access_range(grant).is_none() {
            return name.to_string();
        }
        scope_wording(&scope)
    }

    fn live(&self, owner: &ExecutionOwner) -> Option<(u64, CancellationToken)> {
        let key = turn_key(owner)?;
        let turns = self.turns.lock().expect("permission turns");
        turns
            .get(&key)
            .map(|live| (live.generation, live.cancel.clone()))
    }
}

struct CancelOnDrop(Option<CancellationToken>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            token.cancel();
        }
    }
}

fn v2_kind(kind: &str) -> v2::PermissionOptionKind {
    match kind {
        "allow_always" => v2::PermissionOptionKind::AllowAlways,
        "reject_once" => v2::PermissionOptionKind::RejectOnce,
        "reject_always" => v2::PermissionOptionKind::RejectAlways,
        _ => v2::PermissionOptionKind::AllowOnce,
    }
}

fn option_specs(wording: &str, proved: bool) -> Vec<(&'static str, String, &'static str)> {
    let mut specs = vec![
        ("allow-once", format!("Allow once: {wording}"), "allow_once"),
        (
            "allow-always",
            format!("Allow always: {wording}"),
            "allow_always",
        ),
        (
            "reject-once",
            format!("Reject once: {wording}"),
            "reject_once",
        ),
        (
            "reject-always",
            format!("Reject always: {wording}"),
            "reject_always",
        ),
    ];
    if !proved {
        specs.retain(|spec| spec.2 == "allow_once" || spec.2 == "reject_once");
    }
    specs
}

fn wire_call_id(name: &str, preview: &PermissionPreview) -> String {
    if preview.call_id.is_empty() {
        name.to_string()
    } else {
        preview.call_id.clone()
    }
}

fn decision_from_reply(value: &Value, proved: bool) -> PermissionDecision {
    let outcome = value
        .get("outcome")
        .and_then(|item| item.get("outcome"))
        .and_then(Value::as_str);
    match outcome {
        Some("cancelled") => PermissionDecision::Cancelled,
        Some("selected") => {
            let option = value
                .pointer("/outcome/optionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            match option {
                "allow-once" => PermissionDecision::Allow,
                "reject-once" => PermissionDecision::Deny,
                "allow-always" if proved => PermissionDecision::Allow,
                "reject-always" if proved => PermissionDecision::Deny,
                _ => PermissionDecision::Deny,
            }
        }
        _ => PermissionDecision::Deny,
    }
}

fn remember_option(option: &str) -> Option<PermissionDecision> {
    match option {
        "allow-always" => Some(PermissionDecision::Allow),
        "reject-always" => Some(PermissionDecision::Deny),
        _ => None,
    }
}

#[async_trait]
impl PermissionHandle for AcpPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let preview = PermissionPreview {
            requirement: Default::default(),
            call_id: String::new(),
            summary: summary.to_string(),
            display: None,
            source_agent_id: None,
            source_agent_path: None,
            source_session_id: None,
            execution_owner: None,
            classifier_reason: None,
        };
        self.request_preview(name, &preview, grant).await
    }

    async fn request_preview(
        &self,
        name: &str,
        preview: &PermissionPreview,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.prompt(name, preview, grant, false).await
    }

    async fn request_once(&self, request: &OnceApprovalRequest) -> OnceApprovalReply {
        let Some(preview) = request.host_preview() else {
            return OnceApprovalReply::Denied;
        };
        // With no grant the RPC offers only the two one-shot options and never consults memory.
        match self.prompt(&request.tool_name, &preview, None, true).await {
            PermissionDecision::Allow => {
                OnceApprovalReply::Confirmed(OnceApprovalReceipt::for_binding(&request.binding))
            }
            PermissionDecision::Cancelled => OnceApprovalReply::Cancelled,
            PermissionDecision::Deny | PermissionDecision::AllowSession => {
                OnceApprovalReply::Denied
            }
        }
    }

    fn mode_snapshot(&self) -> Option<(tools::permission::AtomicModeState, u64)> {
        Some(self.mode_state.snapshot())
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

    fn remembered_decision(&self, scope: &ApprovalScope) -> Option<PermissionDecision> {
        let (clean, source) = split_source(scope);
        let key = memory_key(&self.namespace, source.as_deref(), &clean)?;
        self.memory
            .lock()
            .expect("permission memory")
            .get(&key)
            .copied()
    }

    fn remember_decision(&self, scope: &ApprovalScope, decision: PermissionDecision) {
        let (clean, source) = split_source(scope);
        let Some(key) = memory_key(&self.namespace, source.as_deref(), &clean) else {
            return;
        };
        self.memory
            .lock()
            .expect("permission memory")
            .insert(key, decision);
    }

    fn bind_turn(&self, owner: &ExecutionOwner, generation: u64, cancel: &CancellationToken) {
        let Some(key) = turn_key(owner) else {
            return;
        };
        self.turns.lock().expect("permission turns").insert(
            key,
            LiveTurn {
                connection: self.connection,
                generation,
                cancel: cancel.clone(),
            },
        );
    }

    fn clear_turn(&self, owner: &ExecutionOwner, generation: u64) {
        let Some(key) = turn_key(owner) else {
            return;
        };
        let mut turns = self.turns.lock().expect("permission turns");
        if turns
            .get(&key)
            .is_some_and(|live| live.generation == generation)
        {
            turns.remove(&key);
        }
    }
}

fn v1_params(
    cwd: &std::path::Path,
    name: &str,
    session_id: &str,
    wording: &str,
    preview: &PermissionPreview,
    call_id: &str,
    proved: bool,
) -> Option<Value> {
    let (kind, locations, mut content) = crate::events::v1_display_parts(
        cwd,
        name,
        preview.display.as_ref(),
        crate::events::DisplayStage::Preview,
    );
    let reason = preview
        .classifier_reason
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    if !reason.is_empty() {
        content.insert(
            0,
            v1::ToolCallContent::from(v1::ContentBlock::Text(v1::TextContent::new(format!(
                "Auto check: {reason}"
            )))),
        );
    }
    let fields = v1::ToolCallUpdateFields::new()
        .title(subject_title(preview))
        .kind(kind)
        .locations(locations)
        .content(content);
    let options = option_specs(wording, proved)
        .into_iter()
        .map(|(id, name, kind)| {
            let kind = match kind {
                "allow_always" => v1::PermissionOptionKind::AllowAlways,
                "reject_once" => v1::PermissionOptionKind::RejectOnce,
                "reject_always" => v1::PermissionOptionKind::RejectAlways,
                _ => v1::PermissionOptionKind::AllowOnce,
            };
            v1::PermissionOption::new(id, name, kind)
        })
        .collect();
    let request = v1::RequestPermissionRequest::new(
        session_id.to_string(),
        v1::ToolCallUpdate::new(call_id.to_string(), fields),
        options,
    );
    serde_json::to_value(request).ok()
}

fn v2_params(
    cwd: &std::path::Path,
    name: &str,
    session_id: &str,
    wording: &str,
    preview: &PermissionPreview,
    call_id: &str,
    proved: bool,
) -> Option<Value> {
    let title = format!("Permission for {wording}");
    let reason = preview
        .classifier_reason
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let description = if reason.is_empty() {
        format!("Choose for this scope only: {wording}")
    } else {
        format!("Auto check: {reason}\nChoose for this scope only: {wording}")
    };
    let (kind, locations, content) = crate::events::v2_display_parts(
        cwd,
        call_id,
        name,
        preview.display.as_ref(),
        crate::events::DisplayStage::Preview,
    );
    let subject = v2::ToolCallUpdate::new(call_id)
        .title(subject_title(preview))
        .kind(kind)
        .locations(locations)
        .content(content);
    let options = option_specs(wording, proved)
        .into_iter()
        .map(|(id, name, kind)| v2::PermissionOption::new(id, name, v2_kind(kind)))
        .collect();
    let request = v2::RequestPermissionRequest::new(session_id.to_string(), title, options)
        .description(description)
        .subject(v2::RequestPermissionSubject::from(subject));
    serde_json::to_value(request).ok()
}

fn subject_title(preview: &PermissionPreview) -> String {
    if preview.summary.is_empty() {
        "Tool call".to_string()
    } else {
        preview.summary.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{AcpServerOptions, Gateway, WorkspaceProfile};
    use crate::{ServerLimits, SessionStorageLayout};

    #[tokio::test]
    async fn acp_permission_auto_approve_is_mutually_exclusive() {
        let home = tempfile::tempdir().expect("tempdir");
        let storage = SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let shutdown = CancellationToken::new();
        let gateway = Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            AcpServerOptions {
                limits: ServerLimits::default(),
                storage,
                workspace: WorkspaceProfile {
                    namespace: "perm-test".into(),
                    writable_roots: vec![],
                },
                shutdown: shutdown.clone(),
            },
        );
        let perm = AcpPermission::new(
            Arc::new(SessionPermit::default()),
            gateway.peer(),
            ConnectionId::fresh(),
            home.path().to_path_buf(),
            "perm-test".into(),
            ProtocolFlavor::V2,
            shutdown,
        );

        assert!(!perm.bypass());
        assert!(!perm.accept_edits());
        assert!(!perm.auto_approve());

        perm.set_auto_approve(true);
        assert!(perm.auto_approve());
        assert!(!perm.bypass());
        assert!(!perm.accept_edits());

        perm.set_bypass(true);
        assert!(perm.bypass());
        assert!(!perm.auto_approve());
        assert!(!perm.accept_edits());

        perm.set_accept_edits(true);
        assert!(perm.accept_edits());
        assert!(!perm.bypass());
        assert!(!perm.auto_approve());

        perm.set_auto_approve(true);
        assert!(perm.auto_approve());
        assert!(!perm.bypass());
        assert!(!perm.accept_edits());

        perm.set_bypass(false);
        assert!(perm.auto_approve());
        perm.set_auto_approve(false);
        assert!(!perm.auto_approve());
    }

    #[test]
    fn write_permission_details_preserve_edit_kind_in_both_protocols() {
        let mut preview = PermissionPreview::new("write-call", "Overwrite notes.txt (1 lines)");
        preview.display = Some(tools::ToolDisplayData::PermissionDetails(
            "proposed text".into(),
        ));
        for (build, path) in [v1_params, v2_params]
            .into_iter()
            .zip(["/toolCall", "/subject/toolCall"])
        {
            let params = build(
                std::path::Path::new("/tmp"),
                "write_file",
                "session",
                "this file",
                &preview,
                "write-call",
                false,
            )
            .unwrap();
            let call = params.pointer(path).unwrap();
            assert_eq!(call["kind"], "edit", "{params}");
            assert!(call["content"].to_string().contains("proposed text"));
        }
    }

    #[test]
    fn v1_and_v2_permission_requests_include_the_agent_message_tail() {
        let mut preview = PermissionPreview::new("agent-call", "/root/reviewer");
        let body = format!(
            "{}Review only parser.rs.",
            "Review the tests.\n".repeat(500)
        );
        preview.display = Some(tools::ToolDisplayData::PermissionDetails(body));
        for build in [v1_params, v2_params] {
            let params = build(
                std::path::Path::new("/tmp"),
                "send_agent_message",
                "session",
                "this agent note",
                &preview,
                "agent-call",
                false,
            )
            .unwrap();
            assert!(params.to_string().contains("Review only parser.rs."));
        }
    }

    #[test]
    fn v1_and_v2_params_include_classifier_reason_when_present() {
        let mut preview = PermissionPreview::new("bash", "Allow Bash?");
        preview.classifier_reason = Some("modifies protected config".into());
        let v1_json = v1_params(
            std::path::Path::new("/tmp"),
            "bash",
            "s-1",
            "this command",
            &preview,
            "call-1",
            false,
        )
        .unwrap()
        .to_string();
        assert!(
            v1_json.contains("Auto check: modifies protected config"),
            "v1 permission params must include classifier_reason: {v1_json}"
        );

        let v2_val = v2_params(
            std::path::Path::new("/tmp"),
            "bash",
            "s-1",
            "this command",
            &preview,
            "call-1",
            false,
        )
        .unwrap();
        let desc = v2_val["description"].as_str().unwrap_or_default();
        assert!(
            desc.contains("Auto check: modifies protected config"),
            "v2 permission description must include classifier_reason: {v2_val}"
        );
    }
}
