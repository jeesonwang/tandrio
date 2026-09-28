use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::extensions::ExtensionRuntime;
use crate::session::{
    self, session_event_channel, CompactPolicy, ExtensionOps, RewindState, SessionHandle, TurnCtx,
};
use agent::{Agent, AgentBuilder, AgentDefinition, PermissionMode};
use chat::ChatStateHandle;
use mcp::McpServerConfig;
use protocol::ProviderScope;
use sampler::{SamplerConfig, SamplerHandle};
use skills::SkillsConfig;
use tokio::sync::mpsc;
use tools::{PermissionHandle, SessionPolicy, ToolBridge};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Chat(#[from] chat::ChatError),
    #[error("cannot resume session: {0}")]
    Resume(String),
}

#[derive(Clone)]
pub struct SessionWiring {
    pub provider_scope: ProviderScope,
    pub policy: SessionPolicy,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub extension_ops: ExtensionOps,
    pub skills: SkillsConfig,
    pub skill_user_dir: Option<PathBuf>,
    pub skill_home: Option<PathBuf>,
    pub skill_config_dir: Option<PathBuf>,
}

impl SessionWiring {
    pub fn new(provider_scope: ProviderScope) -> Self {
        Self {
            provider_scope,
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            extension_ops: ExtensionOps::disabled(),
            skills: SkillsConfig::default(),
            skill_user_dir: None,
            skill_home: None,
            skill_config_dir: None,
        }
    }

    pub fn with_policy(mut self, policy: SessionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_mcp_servers(mut self, mcp_servers: BTreeMap<String, McpServerConfig>) -> Self {
        self.mcp_servers = mcp_servers;
        self
    }

    pub fn with_extension_ops(mut self, extension_ops: ExtensionOps) -> Self {
        self.extension_ops = extension_ops;
        self
    }

    pub fn with_skills(mut self, skills: SkillsConfig) -> Self {
        self.skills = skills;
        self
    }

    pub fn with_skill_roots(
        mut self,
        skill_user_dir: Option<PathBuf>,
        skill_home: Option<PathBuf>,
        skill_config_dir: Option<PathBuf>,
    ) -> Self {
        self.skill_user_dir = skill_user_dir;
        self.skill_home = skill_home;
        self.skill_config_dir = skill_config_dir;
        self
    }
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
    wiring: SessionWiring,
    max_turns: Option<u32>,
) -> SessionHandle {
    match built.agent.definition.permission_mode {
        PermissionMode::BypassPermissions => permission.set_bypass(true),
        PermissionMode::AcceptEdits => permission.set_accept_edits(true),
        PermissionMode::Default => {}
    }
    let sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
    let (event_tx, event_rx) = session_event_channel();
    let rewind = Arc::new(
        RewindState::new(chat.path()).with_writable_roots(wiring.policy.writable_roots.clone()),
    );
    let extensions = {
        let runtime = ExtensionRuntime::new(
            wiring.mcp_servers,
            cwd.clone(),
            wiring.skills,
            wiring.skill_user_dir,
            wiring.skill_home,
            wiring.skill_config_dir,
        );
        let ops = match runtime.mcp {
            Some(mcp) => ExtensionOps::from_runtime(mcp),
            None => wiring.extension_ops,
        };
        ops.configure_skills(
            runtime.skills_config,
            runtime.discovery_roots,
            Arc::clone(&runtime.skills),
        );
        ops.publish_skills(&built.bridge);
        ops
    };
    let turn_ctx = TurnCtx {
        sampler,
        sampler_events,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat,
        bridge: built.bridge,
        permission,
        cwd,
        provider_scope: wiring.provider_scope,
        policy: wiring.policy,
        events: event_tx,
        max_turns,
        rewind,
        compact: CompactPolicy::new(),
        extensions,
        cmd_tx: mpsc::unbounded_channel().0,
        inject_pause: TurnCtx::idle_inject_pause(),
        accepts_images: true,
        routes: Vec::new(),
        default_thinking_level: protocol::ThinkingLevel::Medium,
        route_name: String::new(),
        reasoning: false,
        thinking_level: TurnCtx::idle_thinking_level(),
        thinking_map: BTreeMap::new(),
        sampling_blocked: false,
        rewind_test_hold: TurnCtx::idle_rewind_hold(),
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
        wiring: SessionWiring,
    ) -> Result<SessionHandle, HostError> {
        Self::new_session_with_max_turns(
            cwd,
            definition,
            sampler,
            permission,
            resume_path,
            None,
            wiring,
        )
        .await
    }

    pub async fn new_session_with_max_turns(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
        max_turns: Option<u32>,
        mut wiring: SessionWiring,
    ) -> Result<SessionHandle, HostError> {
        wiring.provider_scope = sampler.provider_scope.clone();
        let cwd = tokio::fs::canonicalize(cwd).await?;
        let built = build_agent_and_bridge(cwd.clone(), definition);
        let chat = match resume_path {
            Some(path) => ChatStateHandle::load_with_environment(
                path,
                built.agent.system_prompt.clone(),
                Some(built.agent.environment_context.clone()),
            )
            .await
            .map_err(|error| HostError::Resume(error.to_string()))?,
            None => {
                let home = dirs::home_dir().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "home directory not found")
                })?;
                let dir = chat::sessions_dir(&home, &cwd)?;
                chat::ensure_private_session_dir(&dir)?;
                let (_id, path) = chat::create_session_file(&dir)?;
                ChatStateHandle::spawn_with_environment(
                    path,
                    built.agent.system_prompt.clone(),
                    Some(built.agent.environment_context.clone()),
                )
                .await?
            }
        };
        let sampler = SamplerHandle::spawn(sampler);
        Ok(finish_session(
            cwd, built, sampler, chat, permission, wiring, max_turns,
        ))
    }

    pub fn new_session_with_handles(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerHandle,
        chat: ChatStateHandle,
        permission: Arc<dyn PermissionHandle>,
        wiring: SessionWiring,
    ) -> SessionHandle {
        Self::new_session_with_handles_and_max_turns(
            cwd, definition, sampler, chat, permission, wiring, None,
        )
    }

    pub fn new_session_with_handles_and_max_turns(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerHandle,
        chat: ChatStateHandle,
        permission: Arc<dyn PermissionHandle>,
        wiring: SessionWiring,
        max_turns: Option<u32>,
    ) -> SessionHandle {
        let built = build_agent_and_bridge(cwd.clone(), definition);
        finish_session(cwd, built, sampler, chat, permission, wiring, max_turns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionCommand;
    use agent::AgentDefinition;
    use protocol::{ApiBackend, AuthScheme, ConversationItem};
    use tools::AtomicPermission;

    fn unused_sampler(provider_scope: ProviderScope) -> SamplerConfig {
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("k".into()),
            model: provider_scope.model.clone(),
            api_backend: provider_scope.backend,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            query_params: Vec::new(),
            context_window: 256_000,
            context_window_overridden: true,
            max_completion_tokens: 8_192,
            max_completion_tokens_overridden: true,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope,
        }
    }

    fn write_resume_jsonl(path: &std::path::Path) {
        let line = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        std::fs::write(path, format!("{line}\n")).unwrap();
    }

    #[test]
    fn agent_and_turn_ctx_share_the_single_tool_bridge() {
        let built = build_agent_and_bridge(std::env::temp_dir(), AgentDefinition::builtin());
        assert!(Arc::ptr_eq(&built.agent.tools, &built.bridge));
    }

    #[tokio::test]
    async fn new_session_with_max_turns_keeps_caller_policy() {
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let policy = SessionPolicy {
            policy: Default::default(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "caller-scope",
            "grok-4",
        ))
        .with_policy(policy);
        let sampler = unused_sampler(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "overlay-scope",
            "grok-4",
        ));
        let handle = AgentHost::new_session_with_max_turns(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            Arc::new(AtomicPermission::allow_all()),
            Some(resume),
            None,
            wiring,
        )
        .await
        .expect("new_session_with_max_turns should spawn without sampling");
        assert!(handle.policy().enforce_workspace_boundary);
        assert!(handle.policy().bash_verdict().is_none());
        handle.send(SessionCommand::Shutdown);
    }
}
