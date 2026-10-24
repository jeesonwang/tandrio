use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use protocol::ConversationItem;
use tokio_util::sync::CancellationToken;
use tools::{
    SubagentControl, SubagentDelivery, SubagentError, SubagentInterruptResult, SubagentListResult,
    SubagentSnapshot, SubagentSpawnResult, SubagentWaitResult,
};

/// Registered with the root tool bridge before the manager exists.
/// `bind` succeeds once. Calls made before that fail.
pub struct SubagentControlSlot {
    inner: Mutex<Option<Arc<dyn SubagentControl>>>,
}

impl SubagentControlSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
        })
    }

    pub fn bind(&self, control: Arc<dyn SubagentControl>) -> Result<(), SubagentError> {
        let mut slot = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            return Err(SubagentError::Runtime(
                "subagent control is already bound".into(),
            ));
        }
        *slot = Some(control);
        Ok(())
    }

    fn bound(&self) -> Result<Arc<dyn SubagentControl>, SubagentError> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent control is not bound".into()))
    }
}

#[async_trait]
impl SubagentControl for SubagentControlSlot {
    async fn association(&self, parent: &std::path::Path, agent_id: &str, minimal: bool,
        budget: Arc<protocol::ContentBudget>) -> Result<tools::SubagentAssociations, SubagentError> {
        self.bound()?.association(parent, agent_id, minimal, budget).await
    }
    async fn associations(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        self.bound()?.associations(budget).await
    }

    async fn freeze_for_fork(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, SubagentError> {
        self.bound()?.freeze_for_fork(budget).await
    }

    async fn spawn(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        self.bound()?.spawn(message, cancel).await
    }

    async fn send_message(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> Result<String, SubagentError> {
        self.bound()?
            .send_message(id, message, delivery, cancel)
            .await
    }

    async fn wait(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<SubagentWaitResult, SubagentError> {
        self.bound()?.wait(timeout_ms, cancel).await
    }

    async fn interrupt(&self, id: &str) -> Result<SubagentInterruptResult, SubagentError> {
        self.bound()?.interrupt(id).await
    }

    async fn list(&self) -> Result<SubagentListResult, SubagentError> {
        self.bound()?.list().await
    }

    async fn close_all(&self) -> Result<(), SubagentError> {
        self.bound()?.close_all().await
    }

    async fn shutdown(&self) -> Result<(), SubagentError> {
        self.bound()?.shutdown().await
    }

    async fn snapshots(&self) -> Result<Vec<SubagentSnapshot>, SubagentError> {
        self.bound()?.snapshots().await
    }

    fn has_open_agents(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|control| control.has_open_agents())
    }

    fn association_transcript(
        &self,
        association: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.bound()?.association_transcript(association, budget)
    }

    fn read_transcript(&self, id: &str) -> Result<Vec<ConversationItem>, SubagentError> {
        self.bound()?.read_transcript(id)
    }
}
