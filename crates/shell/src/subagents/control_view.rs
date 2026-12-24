use std::sync::Arc;

use async_trait::async_trait;
use protocol::{ConversationItem, ImageSpan};
use tokio_util::sync::CancellationToken;
use tools::{
    AgentControl, AgentInterruptResult, AgentListResult, AgentMessageMode, AgentPath,
    AgentSendResult, AgentSnapshot, AgentSpawnResult, AgentWaitResult, ForkTurns,
    HostCancelOutcome, KillOutcome, PathError, SubagentError, SubagentUserSubmitOutcome,
    TaskLogPage, TaskRecordSnapshot, TreeCleanupReport,
};

use super::AgentTreeManager;

/// Per-caller `AgentControl` view bound to `(caller_session_id, caller_path)`.
///
/// Forwards per-call `(caller_turn_id, caller_call_id)` from `ToolContext` to
/// [`AgentTreeManager`], which coordinates caller-bound taint and idempotency so
/// only accepted mutating operations persist side-effect records.
#[derive(Clone)]
pub struct AgentControlView {
    manager: AgentTreeManager,
    caller_session_id: String,
    caller_path: AgentPath,
}

impl AgentControlView {
    pub fn new(
        manager: AgentTreeManager,
        caller_session_id: impl Into<String>,
        caller_path: AgentPath,
    ) -> Self {
        Self {
            manager: manager.for_tool_calls(),
            caller_session_id: caller_session_id.into(),
            caller_path,
        }
    }

    fn resolve_view_path(&self, raw: &str) -> Result<AgentPath, SubagentError> {
        match self.caller_path.resolve(raw) {
            Ok(path) => Ok(path),
            Err(PathError::NonPathId) => Err(SubagentError::NotFound),
            Err(PathError::InvalidPath(detail)) => Err(SubagentError::InvalidArguments(detail)),
        }
    }
}

pub fn root_control(manager: &AgentTreeManager) -> Arc<AgentControlView> {
    Arc::new(AgentControlView::new(
        manager.clone(),
        manager.root_session_id().to_string(),
        AgentPath::root(),
    ))
}

pub fn child_control_for(
    manager: &AgentTreeManager,
    caller_session_id: impl Into<String>,
    caller_path: AgentPath,
) -> Arc<AgentControlView> {
    Arc::new(AgentControlView::new(
        manager.clone(),
        caller_session_id,
        caller_path,
    ))
}

#[async_trait]
impl AgentControl for AgentControlView {
    async fn spawn_agent(
        &self,
        task_name: &str,
        message: String,
        agent_type: Option<&str>,
        fork_turns: Option<ForkTurns>,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<AgentSpawnResult, SubagentError> {
        self.manager
            .spawn_agent(
                &self.caller_session_id,
                task_name,
                message,
                agent_type,
                fork_turns,
                model,
                reasoning_effort,
                caller_turn_id,
                caller_call_id,
                cancel,
            )
            .await
    }

    async fn send_agent_message(
        &self,
        target: &str,
        message: String,
        mode: AgentMessageMode,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<AgentSendResult, SubagentError> {
        self.manager
            .send_agent_message(
                &self.caller_session_id,
                target,
                mode,
                message,
                caller_turn_id,
                caller_call_id,
                cancel,
            )
            .await
    }

    async fn interrupt_agent(
        &self,
        target: &str,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<AgentInterruptResult, SubagentError> {
        self.manager
            .interrupt_agent(
                &self.caller_session_id,
                target,
                caller_turn_id,
                caller_call_id,
                cancel,
            )
            .await
    }

    async fn cancel_agent(&self, target: &str) -> Result<AgentInterruptResult, SubagentError> {
        let resolved = self.resolve_view_path(target)?;
        self.manager.cancel_agent(resolved.as_str()).await
    }

    async fn cancel_subagent_turn(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<HostCancelOutcome, SubagentError> {
        if !self.caller_path.is_root() {
            return Err(SubagentError::InvalidArguments(
                "host subagent action requires root control".into(),
            ));
        }
        self.manager
            .cancel_agent_turn(root_session_id, target_session_id, expected_turn_id)
            .await
    }

    async fn submit_subagent_user_message(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        text: String,
        image_spans: Vec<ImageSpan>,
        expected_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        if !self.caller_path.is_root() {
            return Err(SubagentError::InvalidArguments(
                "host subagent action requires root control".into(),
            ));
        }
        self.manager
            .submit_user_message(
                root_session_id,
                target_session_id,
                text,
                image_spans,
                expected_turn_id,
            )
            .await
    }

    async fn submit_subagent_user_skill(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        skill_name: &str,
        args: String,
        original_input: String,
        expected_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        if !self.caller_path.is_root() {
            return Err(SubagentError::InvalidArguments(
                "host subagent action requires root control".into(),
            ));
        }
        self.manager
            .submit_user_skill(
                root_session_id,
                target_session_id,
                skill_name,
                &args,
                &original_input,
                expected_turn_id,
            )
            .await
    }

    async fn submit_subagent_skill_input(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        input: tools::SubagentSkillInput,
        expected_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        if !self.caller_path.is_root() {
            return Err(SubagentError::InvalidArguments(
                "host subagent action requires root control".into(),
            ));
        }
        self.manager
            .submit_user_skill_input(root_session_id, target_session_id, input, expected_turn_id)
            .await
    }

    async fn list_agents(
        &self,
        path_prefix: Option<&str>,
    ) -> Result<AgentListResult, SubagentError> {
        self.manager
            .list_agents(&self.caller_session_id, path_prefix)
            .await
    }

    async fn wait_agent(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<AgentWaitResult, SubagentError> {
        self.manager
            .wait_agent(&self.caller_session_id, Some(timeout_ms), cancel)
            .await
    }

    async fn terminate_agent(&self, target_path: &str) -> Result<TreeCleanupReport, SubagentError> {
        let resolved = self.resolve_view_path(target_path)?;
        self.manager.terminate_agent(resolved.as_str()).await
    }

    async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
        self.manager.shutdown_descendants().await
    }

    async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
        self.manager.snapshots().await
    }

    fn has_open_agents(&self) -> bool {
        self.manager.has_open_agents()
    }

    fn read_transcript(&self, target_path: &str) -> Result<Vec<ConversationItem>, SubagentError> {
        let resolved = self.resolve_view_path(target_path)?;
        self.manager.read_transcript(resolved.as_str())
    }

    fn agent_cwd(&self, target_path: &str) -> Option<std::path::PathBuf> {
        let resolved = self.resolve_view_path(target_path).ok()?;
        if !resolved.matches_prefix(&self.caller_path) {
            return None;
        }
        self.manager.agent_cwd(resolved.as_str())
    }

    async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
        self.manager.list_tree_tasks().await
    }

    async fn read_tree_task_log_page(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<TaskLogPage, SubagentError> {
        self.manager
            .read_tree_task_log_page(owner_session_id, task_id, offset, length)
            .await
    }

    async fn kill_tree_task(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
    ) -> Result<KillOutcome, SubagentError> {
        self.manager.kill_tree_task(owner_session_id, task_id).await
    }

    async fn background_subagent_bash(
        &self,
        root_session_id: &str,
        target_session_id: &str,
    ) -> Result<tools::BackgroundTransferOutcome, tools::TransferError> {
        if !self.caller_path.is_root() {
            return Err(tools::TransferError::Other(
                "host subagent action requires root control".into(),
            ));
        }
        self.manager
            .background_agent_bash(root_session_id, target_session_id)
            .await
    }

    async fn association(
        &self,
        parent: &std::path::Path,
        agent_id: &str,
        minimal: bool,
        budget: Arc<protocol::ContentBudget>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        self.manager
            .association(parent, agent_id, minimal, budget)
            .await
    }

    async fn associations(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        self.manager.associations(budget).await
    }

    fn association_transcript(
        &self,
        association: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.manager.association_transcript(association, budget)
    }

    fn replay_association_transcript(
        &self,
        association: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.manager
            .replay_association_transcript(association, budget)
    }

    async fn freeze_for_fork(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, SubagentError> {
        if self.caller_session_id != self.manager.root_session_id() {
            return Ok(protocol::ForkTree::default());
        }
        self.manager.freeze_for_fork(budget).await
    }
}
