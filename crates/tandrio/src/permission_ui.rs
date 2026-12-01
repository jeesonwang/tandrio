use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use tools::permission::PermissionModeFlags;
use tools::{PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview};

pub struct PermissionAsk {
    pub name: String,
    pub summary: String,
    pub preview: Option<PermissionPreview>,
    pub grant: Option<PermissionGrant>,
    pub reply: oneshot::Sender<PermissionDecision>,
}

impl PermissionAsk {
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
    mode_state: PermissionModeFlags,
    grants: Mutex<HashSet<PermissionGrant>>,
    asks: mpsc::UnboundedSender<PermissionAsk>,
}

impl InteractivePermission {
    pub fn pair() -> (Arc<Self>, mpsc::UnboundedReceiver<PermissionAsk>) {
        let (asks, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                mode_state: PermissionModeFlags::new_default(),
                grants: Mutex::new(HashSet::new()),
                asks,
            }),
            rx,
        )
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
    async fn send_request(
        &self,
        name: &str,
        summary: &str,
        preview: Option<PermissionPreview>,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let (reply, rx) = oneshot::channel();
        if self
            .asks
            .send(PermissionAsk {
                name: name.to_string(),
                summary: summary.to_string(),
                preview,
                grant,
                reply,
            })
            .is_err()
        {
            return PermissionDecision::Cancelled;
        }
        rx.await.unwrap_or(PermissionDecision::Cancelled)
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
            name: "docs__search".into(),
            summary: "q".into(),
            preview: None,
            grant: Some(PermissionGrant::McpTool {
                server: "docs".into(),
                tool: "search".into(),
                config_fingerprint: "secret-fingerprint".into(),
            }),
            reply,
        };
        assert_eq!(ask.display_name(), "docs / search");
        let debug = format!("{ask:?}");
        assert!(!debug.contains("secret-fingerprint"), "{debug}");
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
}
