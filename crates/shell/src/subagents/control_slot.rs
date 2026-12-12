use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use protocol::{ConversationItem, ImageSpan};
use tokio_util::sync::CancellationToken;
use tools::{
    AgentControl, AgentInterruptResult, AgentListResult, AgentMessageMode, AgentSendResult,
    AgentSnapshot, AgentSpawnResult, AgentWaitResult, ForkTurns, HostCancelOutcome, KillOutcome,
    SubagentError, SubagentUserSubmitOutcome, TaskLogPage, TaskRecordSnapshot, TreeCleanupReport,
};

/// Registered with a tool bridge before the session id / manager binding completes.
/// `bind` succeeds once. Calls made before binding fail.
pub struct AgentControlSlot {
    inner: Mutex<Option<Arc<dyn AgentControl>>>,
}

impl AgentControlSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
        })
    }

    pub fn bind(&self, control: Arc<dyn AgentControl>) -> Result<(), SubagentError> {
        let mut slot = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            return Err(SubagentError::Runtime(
                "agent control is already bound".into(),
            ));
        }
        *slot = Some(control);
        Ok(())
    }

    fn bound(&self) -> Result<Arc<dyn AgentControl>, SubagentError> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| SubagentError::Runtime("agent control is not bound".into()))
    }
}

#[async_trait]
impl AgentControl for AgentControlSlot {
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
        self.bound()?
            .spawn_agent(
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
        self.bound()?
            .send_agent_message(
                target,
                message,
                mode,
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
        self.bound()?
            .interrupt_agent(target, caller_turn_id, caller_call_id, cancel)
            .await
    }

    async fn cancel_agent(&self, target: &str) -> Result<AgentInterruptResult, SubagentError> {
        self.bound()?.cancel_agent(target).await
    }

    async fn cancel_subagent_turn(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<HostCancelOutcome, SubagentError> {
        self.bound()?
            .cancel_subagent_turn(root_session_id, target_session_id, expected_turn_id)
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
        self.bound()?
            .submit_subagent_user_message(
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
        self.bound()?
            .submit_subagent_user_skill(
                root_session_id,
                target_session_id,
                skill_name,
                args,
                original_input,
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
        self.bound()?
            .submit_subagent_skill_input(
                root_session_id,
                target_session_id,
                input,
                expected_turn_id,
            )
            .await
    }

    async fn list_agents(
        &self,
        path_prefix: Option<&str>,
    ) -> Result<AgentListResult, SubagentError> {
        self.bound()?.list_agents(path_prefix).await
    }

    async fn wait_agent(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<AgentWaitResult, SubagentError> {
        self.bound()?.wait_agent(timeout_ms, cancel).await
    }

    async fn terminate_agent(&self, target_path: &str) -> Result<TreeCleanupReport, SubagentError> {
        self.bound()?.terminate_agent(target_path).await
    }

    async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
        self.bound()?.shutdown_descendants().await
    }

    async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
        self.bound()?.snapshots().await
    }

    fn has_open_agents(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|control| control.has_open_agents())
    }

    fn read_transcript(&self, target_path: &str) -> Result<Vec<ConversationItem>, SubagentError> {
        self.bound()?.read_transcript(target_path)
    }

    fn agent_cwd(&self, target_path: &str) -> Option<std::path::PathBuf> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(|control| control.agent_cwd(target_path))
    }

    async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
        self.bound()?.list_tree_tasks().await
    }

    async fn read_tree_task_log_page(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<TaskLogPage, SubagentError> {
        self.bound()?
            .read_tree_task_log_page(owner_session_id, task_id, offset, length)
            .await
    }

    async fn kill_tree_task(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
    ) -> Result<KillOutcome, SubagentError> {
        self.bound()?
            .kill_tree_task(owner_session_id, task_id)
            .await
    }

    async fn background_subagent_bash(
        &self,
        root_session_id: &str,
        target_session_id: &str,
    ) -> Result<tools::BackgroundTransferOutcome, tools::TransferError> {
        let control = self
            .bound()
            .map_err(|err| tools::TransferError::Other(err.to_string()))?;
        control
            .background_subagent_bash(root_session_id, target_session_id)
            .await
    }

    async fn association(
        &self,
        parent: &std::path::Path,
        agent_id: &str,
        minimal: bool,
        budget: Arc<protocol::ContentBudget>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        self.bound()?
            .association(parent, agent_id, minimal, budget)
            .await
    }

    async fn associations(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        self.bound()?.associations(budget).await
    }

    fn association_transcript(
        &self,
        association: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.bound()?.association_transcript(association, budget)
    }

    fn replay_association_transcript(
        &self,
        association: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.bound()?
            .replay_association_transcript(association, budget)
    }

    async fn freeze_for_fork(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, SubagentError> {
        self.bound()?.freeze_for_fork(budget).await
    }
}
