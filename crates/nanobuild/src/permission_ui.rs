use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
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
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<HashSet<PermissionGrant>>,
    asks: mpsc::UnboundedSender<PermissionAsk>,
}

impl InteractivePermission {
    pub fn pair() -> (Arc<Self>, mpsc::UnboundedReceiver<PermissionAsk>) {
        let (asks, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                bypass: AtomicBool::new(false),
                accept_edits: AtomicBool::new(false),
                grants: Mutex::new(HashSet::new()),
                asks,
            }),
            rx,
        )
    }

    pub fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }

    pub fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }

    pub fn set_accept_edits(&self, on: bool) {
        self.accept_edits.store(on, Ordering::SeqCst);
    }

    pub fn accept_edits(&self) -> bool {
        self.accept_edits.load(Ordering::SeqCst)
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

    pub async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        <Self as PermissionHandle>::request(self, name, summary, grant).await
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub enum PermissionSlot {
    Shown,
    Queued,
}

#[derive(Debug, Default)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct PermissionQueue {
    active: Option<PermissionAsk>,
    queued: VecDeque<PermissionAsk>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl PermissionQueue {
    pub fn push(&mut self, ask: PermissionAsk) -> PermissionSlot {
        if self.active.is_none() {
            self.active = Some(ask);
            PermissionSlot::Shown
        } else {
            self.queued.push_back(ask);
            PermissionSlot::Queued
        }
    }

    pub fn active(&self) -> Option<&PermissionAsk> {
        self.active.as_ref()
    }

    /// Sends `decision` to the active ask and promotes the next one.
    /// Returns whether a queued ask is now active.
    pub fn resolve_active(&mut self, decision: PermissionDecision) -> bool {
        let Some(ask) = self.active.take() else {
            return false;
        };
        let _ = ask.reply.send(decision);
        self.promote()
    }

    pub fn drop_agent(&mut self, agent_id: &str) {
        let active_matches = match self.active.as_ref() {
            Some(ask) => permission_agent_id(ask) == Some(agent_id),
            None => false,
        };
        if active_matches {
            if let Some(ask) = self.active.take() {
                let _ = ask.reply.send(PermissionDecision::Cancelled);
            }
        }
        let mut kept = VecDeque::new();
        while let Some(ask) = self.queued.pop_front() {
            if permission_agent_id(&ask) == Some(agent_id) {
                let _ = ask.reply.send(PermissionDecision::Cancelled);
            } else {
                kept.push_back(ask);
            }
        }
        self.queued = kept;
        if self.active.is_none() {
            let _ = self.promote();
        }
    }

    pub fn drop_closed(&mut self) {
        let active_closed = match self.active.as_ref() {
            Some(ask) => ask.reply.is_closed(),
            None => false,
        };
        if active_closed {
            self.active = None;
        }
        let mut kept = VecDeque::new();
        while let Some(ask) = self.queued.pop_front() {
            if !ask.reply.is_closed() {
                kept.push_back(ask);
            }
        }
        self.queued = kept;
        if self.active.is_none() {
            let _ = self.promote();
        }
    }

    fn promote(&mut self) -> bool {
        while let Some(next) = self.queued.pop_front() {
            if next.reply.is_closed() {
                continue;
            }
            self.active = Some(next);
            return true;
        }
        false
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn permission_agent_id(ask: &PermissionAsk) -> Option<&str> {
    ask.preview
        .as_ref()
        .and_then(|preview| preview.source_agent_id.as_deref())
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
}
