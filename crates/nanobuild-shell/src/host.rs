use std::path::PathBuf;
use std::sync::Arc;

use nanobuild_agent::{Agent, AgentBuilder, AgentDefinition, PermissionMode};
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{SamplerConfig, SamplerHandle};
use nanobuild_tools::{PermissionHandle, ToolBridge};
use tokio::sync::mpsc;

use crate::session::{self, SessionHandle, TurnCtx};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Chat(#[from] nanobuild_chat::ChatError),
    #[error("cannot resume session: {0}")]
    Resume(String),
}

pub struct AgentHost;

struct BuiltTools {
    agent: Agent,
    bridge: Arc<ToolBridge>,
}

fn build_agent_and_bridge(cwd: PathBuf, definition: AgentDefinition) -> BuiltTools {
    let bridge = Arc::new(ToolBridge::mvp());
    let agent = AgentBuilder::new(cwd, definition)
        .tools(bridge.clone())
        .build();
    BuiltTools { agent, bridge }
}

fn finish_session(
    cwd: PathBuf,
    built: BuiltTools,
    sampler: SamplerHandle,
    chat: ChatStateHandle,
    permission: Arc<dyn PermissionHandle>,
    model: String,
    max_turns: Option<u32>,
) -> SessionHandle {
    match built.agent.definition.permission_mode {
        PermissionMode::BypassPermissions => permission.set_bypass(true),
        PermissionMode::AcceptEdits => permission.set_accept_edits(true),
        PermissionMode::Default => {}
    }
    let sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let turn_ctx = TurnCtx {
        sampler,
        sampler_events,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat,
        bridge: built.bridge,
        permission,
        cwd,
        model,
        events: event_tx,
        max_turns,
    };
    session::spawn(built.agent, turn_ctx, event_rx)
}

impl AgentHost {
    pub async fn new_session(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
    ) -> Result<SessionHandle, HostError> {
        Self::new_session_with_max_turns(cwd, definition, sampler, permission, resume_path, None)
            .await
    }

    pub async fn new_session_with_max_turns(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
        max_turns: Option<u32>,
    ) -> Result<SessionHandle, HostError> {
        let cwd = tokio::fs::canonicalize(cwd).await?;
        let built = build_agent_and_bridge(cwd.clone(), definition);
        let chat = match resume_path {
            Some(path) => ChatStateHandle::load(path, built.agent.system_prompt.clone())
                .await
                .map_err(|error| HostError::Resume(error.to_string()))?,
            None => {
                let home = dirs::home_dir().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "home directory not found")
                })?;
                let dir = nanobuild_chat::sessions_dir(&home, &cwd)?;
                tokio::fs::create_dir_all(&dir).await?;
                let (_id, path) = nanobuild_chat::create_session_file(&dir)?;
                ChatStateHandle::spawn(path, built.agent.system_prompt.clone()).await?
            }
        };
        let model = sampler.model.clone();
        let sampler = SamplerHandle::spawn(sampler);
        Ok(finish_session(
            cwd, built, sampler, chat, permission, model, max_turns,
        ))
    }

    pub fn new_session_with_handles(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerHandle,
        chat: ChatStateHandle,
        permission: Arc<dyn PermissionHandle>,
        model: String,
    ) -> SessionHandle {
        Self::new_session_with_handles_and_max_turns(
            cwd, definition, sampler, chat, permission, model, None,
        )
    }

    pub fn new_session_with_handles_and_max_turns(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerHandle,
        chat: ChatStateHandle,
        permission: Arc<dyn PermissionHandle>,
        model: String,
        max_turns: Option<u32>,
    ) -> SessionHandle {
        let built = build_agent_and_bridge(cwd.clone(), definition);
        finish_session(cwd, built, sampler, chat, permission, model, max_turns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_and_turn_ctx_share_the_single_tool_bridge() {
        let built = build_agent_and_bridge(std::env::temp_dir(), AgentDefinition::builtin());
        assert!(Arc::ptr_eq(&built.agent.tools, &built.bridge));
    }
}
