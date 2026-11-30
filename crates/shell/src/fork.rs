//! Actor-owned fork barriers. No additional event receiver is ever acquired.
use crate::{SessionCommand, SessionHandle};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
pub struct ForkHandle {
    pub(crate) cmd: mpsc::UnboundedSender<SessionCommand>,
    pub(crate) path: std::path::PathBuf,
    pub(crate) chat: chat::ChatStateHandle,
    pub(crate) children: Option<Arc<dyn tools::AgentControl>>,
}
impl ForkHandle {
    pub(crate) async fn freeze_actor(&self) -> Result<oneshot::Sender<()>, String> {
        let (hold, release) = oneshot::channel();
        let (respond_to, ready) = oneshot::channel();
        self.cmd
            .send(SessionCommand::ForkBarrier {
                release,
                respond_to,
            })
            .map_err(|_| "session actor closed".to_string())?;
        tokio::time::timeout(std::time::Duration::from_secs(30), ready)
            .await
            .map_err(|_| "fork barrier unconfirmed".to_string())?
            .map_err(|_| "session actor closed".to_string())??;
        Ok(hold)
    }

    pub async fn fork_history(
        self,
        transactions: chat::SessionTransactions,
        target: chat::SessionDescriptor,
    ) -> Result<chat::ForkedSession, String> {
        let budget = transactions.content_budget();
        let children = match &self.children {
            Some(children) => children
                .freeze_for_fork(budget)
                .await
                .map_err(|e| e.to_string())?,
            None => freeze_disk_tree(&self.path, budget).await?,
        };
        let _actor = self.freeze_actor().await?;
        self.chat
            .fork_with_children(transactions, target, children)
            .await
            .map_err(|e| e.to_string())
    }
    pub(crate) async fn freeze(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<(protocol::FrozenHistory, protocol::ForkTree), String> {
        let tree = match &self.children {
            Some(children) => children
                .freeze_for_fork(budget.clone())
                .await
                .map_err(|e| e.to_string())?,
            None => freeze_disk_tree(&self.path, budget.clone()).await?,
        };
        let actor = self.freeze_actor().await?;
        let mut history = self
            .chat
            .freeze_for_fork(budget)
            .await
            .map_err(|e| e.to_string())?;
        history.hold = Box::new((history.hold, actor));
        Ok((history, tree))
    }
}
impl SessionHandle {
    pub async fn fork_tree(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, String> {
        match self.subagent_control() {
            Some(control) => control
                .freeze_for_fork(budget)
                .await
                .map_err(|e| e.to_string()),
            None => freeze_disk_tree(&self.session_path(), budget).await,
        }
    }
}

/// Disk-only trees still acquire every native history lease before reading.
pub async fn freeze_disk_tree(
    path: &std::path::Path,
    budget: Option<Arc<protocol::ContentBudget>>,
) -> Result<protocol::ForkTree, String> {
    crate::subagents::manager::freeze_disk_tree(path, budget).await
}
