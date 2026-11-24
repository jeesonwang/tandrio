use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::extensions::ExtensionRuntime;
use crate::session::{
    self, bind_recorded_route, in_effect_endpoint, last_route, memory_from_parts,
    publish_in_effect, sampler_config_from_route, session_event_channel, thinking_for_snapshot,
    AgentEventCorrelation, AgentInboxDrainer, ChangesLedger, CompactPolicy, ExtensionOps,
    RewindState, RouteMemoryState, RouteSnapshot, SessionEvent, SessionEventSender, SessionHandle,
    TurnCtx, INTERJECTION_NOTE, SUBAGENT_FOLLOWUP_NOTE,
};
use agent::{
    Agent, AgentBuilder, AgentCapabilities, AgentDefinition, DelegationPromptMode, PermissionMode,
    RoleCatalog,
};
use chat::ChatStateHandle;
use mcp::McpServerConfig;
use protocol::{ProviderScope, RouteItem, ThinkingLevel};
use sampler::{SamplerConfig, SamplerHandle};
use skills::SkillsConfig;
use tokio::sync::mpsc;
use tools::{
    AgentControl, AgentPath, FileOpLock, PermissionHandle, SessionPolicy, SubagentControl,
    ToolBridge, ToolScope, WaitBounds, V2_AGENT_COORDINATION_TOOLS,
};

use crate::subagents::{
    fork as subagent_fork, AgentControlSlot, AgentInboxDrainerSlot, AgentTreeManager,
    AgentTreeManagerConfig, CallerTaintSession, ChildConfigResolver, ChildSamplerFactory,
    ChildSessionConfig, ChildSessionFactory, ChildSessionObserver, SubagentBoot, SubagentBootV2,
    SubagentControlSlot, SubagentManager, SubagentOrigins, SubagentParent,
    DEFAULT_MAX_RESIDENT_SUBAGENTS,
};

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
    /// Catalog consulted when a stored route is restored. Empty in tests.
    pub routes: Vec<RouteSnapshot>,
    pub default_thinking_level: ThinkingLevel,
    /// Process-start route. Resume builds the sampler from this snapshot.
    pub startup_route: Option<RouteSnapshot>,
    /// Slot `/model` updates. `/new` and `/clear` read it at call time.
    pub live_route: Option<Arc<Mutex<RouteSnapshot>>>,
    /// Snapshot used to build this session's sampler.
    pub active_route: Option<RouteSnapshot>,
    /// New files append `active_route`. Resume never does.
    pub persist_new_route: bool,
    /// Root sessions start enabled. Child sessions do not use this wiring.
    pub subagents_enabled: bool,
    pub task_log_limit_bytes: Option<u64>,
    pub session_log_limit_bytes: Option<u64>,
    pub background_task_auto_wake: bool,
    pub max_resident_subagents: usize,
    pub wait_bounds: WaitBounds,
    pub role_catalog: RoleCatalog,
    pub tool_scope: ToolScope,
    pub can_background_bash: bool,
    file_op_lock: Option<FileOpLock>,
    child_config_resolver: Option<Arc<dyn ChildConfigResolver>>,
    subagent_origins: SubagentOrigins,
    child_sampler_factory: Option<ChildSamplerFactory>,
    child_observer: Option<ChildSessionObserver>,
    sampler_override: Arc<Mutex<Option<SamplerHandle>>>,
    prepared_subagent_boot: Arc<Mutex<Option<SubagentBoot>>>,
    prepared_subagent_boot_v2: Arc<Mutex<Option<SubagentBootV2>>>,
    /// Test seam. Production startup leaves this false.
    fail_subagent_bind: bool,
    inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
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
            routes: Vec::new(),
            default_thinking_level: ThinkingLevel::Medium,
            startup_route: None,
            live_route: None,
            active_route: None,
            persist_new_route: false,
            subagents_enabled: true,
            task_log_limit_bytes: None,
            session_log_limit_bytes: None,
            background_task_auto_wake: true,
            max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
            wait_bounds: WaitBounds::default(),
            role_catalog: RoleCatalog::builtin(),
            tool_scope: ToolScope::All,
            can_background_bash: true,
            file_op_lock: None,
            child_config_resolver: None,
            subagent_origins: SubagentOrigins::default(),
            child_sampler_factory: None,
            child_observer: None,
            sampler_override: Arc::new(Mutex::new(None)),
            prepared_subagent_boot: Arc::new(Mutex::new(None)),
            prepared_subagent_boot_v2: Arc::new(Mutex::new(None)),
            fail_subagent_bind: false,
            inbox_drainer: None,
        }
    }

    pub fn with_max_resident_subagents(mut self, max_resident: usize) -> Self {
        self.max_resident_subagents = max_resident;
        self
    }

    pub fn with_wait_bounds(mut self, bounds: WaitBounds) -> Self {
        self.wait_bounds = bounds;
        self
    }

    pub fn with_role_catalog(mut self, catalog: RoleCatalog) -> Self {
        self.role_catalog = catalog;
        self
    }

    pub fn with_tool_scope(mut self, scope: ToolScope) -> Self {
        self.tool_scope = scope;
        self
    }

    pub fn with_can_background_bash(mut self, enabled: bool) -> Self {
        self.can_background_bash = enabled;
        self
    }

    pub fn with_prepared_subagent_boot_v2(self, boot: SubagentBootV2) -> Self {
        *self
            .prepared_subagent_boot_v2
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(boot);
        self
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn with_inbox_drainer(mut self, drainer: Arc<dyn AgentInboxDrainer>) -> Self {
        self.inbox_drainer = Some(drainer);
        self
    }

    pub fn with_child_config_resolver(mut self, resolver: Arc<dyn ChildConfigResolver>) -> Self {
        self.child_config_resolver = Some(resolver);
        self
    }

    pub fn with_background_task_auto_wake(mut self, enabled: bool) -> Self {
        self.background_task_auto_wake = enabled;
        self
    }

    pub fn with_task_log_limits(
        mut self,
        task_limit_bytes: Option<u64>,
        session_limit_bytes: Option<u64>,
    ) -> Self {
        self.task_log_limit_bytes = task_limit_bytes;
        self.session_log_limit_bytes = session_limit_bytes;
        self
    }

    pub fn child_config_resolver(&self) -> Option<Arc<dyn ChildConfigResolver>> {
        self.child_config_resolver.clone()
    }

    pub fn with_subagent_origins(mut self, origins: SubagentOrigins) -> Self {
        self.subagent_origins = origins;
        self
    }

    pub fn subagent_origins(&self) -> &SubagentOrigins {
        &self.subagent_origins
    }

    /// Force `bind_subagent_manager` to fail. The session must not start.
    pub fn with_fail_subagent_bind(mut self) -> Self {
        self.fail_subagent_bind = true;
        self
    }

    pub fn with_child_sampler_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync + 'static,
    {
        self.child_sampler_factory = Some(Arc::new(factory));
        self
    }

    pub fn with_child_observer<F>(mut self, observer: F) -> Self
    where
        F: Fn(&SessionHandle) + Send + Sync + 'static,
    {
        self.child_observer = Some(Arc::new(observer));
        self
    }

    pub fn with_sampler_override(self, sampler: SamplerHandle) -> Self {
        *self
            .sampler_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sampler);
        self
    }

    pub fn with_prepared_subagent_boot(self, boot: SubagentBoot) -> Self {
        *self
            .prepared_subagent_boot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(boot);
        self
    }

    pub fn with_subagents(mut self, enabled: bool) -> Self {
        self.subagents_enabled = enabled;
        self
    }

    pub fn with_file_op_lock(mut self, lock: FileOpLock) -> Self {
        self.file_op_lock = Some(lock);
        self
    }

    pub fn with_route_catalog(
        mut self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
    ) -> Self {
        self.routes = routes;
        self.default_thinking_level = default_thinking_level;
        self
    }

    pub fn with_route_slots(
        mut self,
        startup: RouteSnapshot,
        live: Arc<Mutex<RouteSnapshot>>,
    ) -> Self {
        self.startup_route = Some(startup);
        self.live_route = Some(live);
        self
    }

    pub fn with_active_route(mut self, route: RouteSnapshot) -> Self {
        self.active_route = Some(route);
        self
    }

    pub fn with_persisted_routes(mut self, persist: bool) -> Self {
        self.persist_new_route = persist;
        self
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

struct SessionHandles {
    sampler: SamplerHandle,
    chat: ChatStateHandle,
    permission: Arc<dyn PermissionHandle>,
}

fn build_agent_and_bridge(
    cwd: PathBuf,
    definition: AgentDefinition,
    file_op_lock: Option<FileOpLock>,
    delegation: DelegationPromptMode,
    subagent_slot: Option<Arc<SubagentControlSlot>>,
) -> BuiltTools {
    let mut bridge = match file_op_lock {
        Some(lock) => ToolBridge::mvp().with_file_op_lock(lock),
        None => ToolBridge::mvp(),
    };
    if let Some(slot) = subagent_slot {
        bridge.register_subagents(slot as Arc<dyn SubagentControl>);
    }
    let bridge = Arc::new(bridge);
    let agent = AgentBuilder::new(cwd, definition)
        .tools(bridge.clone())
        .delegation_prompt_mode(delegation)
        .build();
    BuiltTools { agent, bridge }
}

fn build_agent_and_bridge_v2(
    cwd: PathBuf,
    definition: AgentDefinition,
    wiring: &SessionWiring,
    agent_slot: Option<Arc<AgentControlSlot>>,
) -> BuiltTools {
    let effective_can_bg = wiring.can_background_bash && wiring.tool_scope.allows("bash");
    let effective_scope = subagent_fork::tighten_scope_for_background_bash(
        wiring.tool_scope.clone(),
        effective_can_bg,
    );
    let mut bridge = ToolBridge::mvp()
        .with_can_background_bash(effective_can_bg)
        .with_tool_scope(effective_scope.clone());
    if let Some(lock) = wiring.file_op_lock.clone() {
        bridge = bridge.with_file_op_lock(lock);
    }
    if let Some(slot) = agent_slot {
        if V2_AGENT_COORDINATION_TOOLS
            .iter()
            .any(|name| effective_scope.allows(name))
        {
            bridge.register_agents(slot as Arc<dyn AgentControl>, wiring.wait_bounds);
        }
    }
    let bridge = Arc::new(bridge);
    let registered_tools: BTreeSet<String> = bridge
        .tool_definitions()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    let fallback_route = wiring
        .active_route
        .as_ref()
        .or(wiring.startup_route.as_ref())
        .or_else(|| wiring.routes.first());
    let available_models = match fallback_route {
        Some(route) => subagent_fork::available_model_options(&wiring.routes, route),
        None => Vec::new(),
    };
    let available_roles = if registered_tools.contains("spawn_agent") {
        wiring.role_catalog.roles().into_iter().cloned().collect()
    } else {
        Vec::new()
    };
    let caps = AgentCapabilities {
        self_path: AgentPath::ROOT_STR.to_string(),
        role_name: "default".to_string(),
        role_instructions: String::new(),
        can_background_bash: effective_can_bg && registered_tools.contains("bash"),
        max_resident_subagents: wiring.max_resident_subagents,
        wait_bounds: wiring.wait_bounds,
        available_roles,
        available_models,
        registered_tools,
    };
    let agent = AgentBuilder::new(cwd, definition)
        .tools(Arc::clone(&bridge))
        .with_capabilities(caps)
        .build();
    BuiltTools { agent, bridge }
}

struct SessionBoot {
    state: RouteMemoryState,
    routes: Vec<RouteSnapshot>,
    default_thinking_level: ThinkingLevel,
    startup_route: Option<RouteSnapshot>,
    live_route: Option<Arc<Mutex<RouteSnapshot>>>,
    sampling_blocked: bool,
    notices: Vec<String>,
    max_turns: Option<u32>,
}

fn session_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_string()
}

fn open_changes_blocking(resume: bool, cwd: &Path, session_path: &Path) -> Arc<ChangesLedger> {
    ChangesLedger::open_stored(
        resume,
        session_stem(session_path),
        cwd.to_path_buf(),
        session_path.to_path_buf(),
    )
}

fn open_task_log_store(
    chat: &ChatStateHandle,
    log_config: tools::TaskLogConfig,
    event_tx: &SessionEventSender,
) -> Arc<tools::TaskLogStore> {
    match chat.persistent_path() {
        Some(session_path) => {
            match tools::TaskLogStore::new_persistent(&session_path, log_config.clone()) {
                Ok(store) => Arc::new(store),
                Err(err) => {
                    let _ = event_tx.send(SessionEvent::Notice {
                        text: format!(
                            "background task storage unavailable, falling back to in-memory: {err}"
                        ),
                    });
                    Arc::new(tools::TaskLogStore::in_memory(log_config))
                }
            }
        }
        None => Arc::new(tools::TaskLogStore::in_memory(log_config)),
    }
}

fn finish_session(
    cwd: PathBuf,
    built: BuiltTools,
    SessionHandles {
        sampler,
        chat,
        permission,
    }: SessionHandles,
    wiring: SessionWiring,
    boot: SessionBoot,
    changes: Option<Arc<crate::ChangesLedger>>,
) -> crate::session::PreparedSession {
    match built.agent.definition.permission_mode {
        PermissionMode::BypassPermissions => permission.set_bypass(true),
        PermissionMode::AcceptEdits => permission.set_accept_edits(true),
        PermissionMode::Default => {}
    }
    let sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
    let (event_tx, event_rx) = session_event_channel();
    for text in boot.notices {
        let _ = event_tx.send(SessionEvent::Notice { text });
    }
    let rewind = Arc::new(
        RewindState::new(chat.path()).with_writable_roots(wiring.policy.writable_roots.clone()),
    );
    let subagents_enabled = wiring.subagents_enabled;
    let mcp_servers = wiring.mcp_servers.clone();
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
    let executor_session_id = session_stem(&chat.path());
    let log_config = tools::TaskLogConfig {
        task_limit_bytes: wiring.task_log_limit_bytes.unwrap_or(tools::DEFAULT_TASK_LIMIT_BYTES),
        session_limit_bytes: wiring.session_log_limit_bytes.unwrap_or(tools::DEFAULT_SESSION_LIMIT_BYTES),
        writer_queue_capacity: tools::DEFAULT_WRITER_QUEUE_CAPACITY,
    };
    let store = open_task_log_store(&chat, log_config, &event_tx);
    built.bridge.tasks.set_log_store(store);
    built.bridge.bind_owner_session_id(executor_session_id.clone());

    let live_root_policy = Some(Arc::new(std::sync::RwLock::new(wiring.policy.clone())));
    let caller_taint = Some(Arc::new(CallerTaintSession::new(executor_session_id.clone())));
    let root_wait_bounds = wiring.wait_bounds;
    let root_max_resident = wiring.max_resident_subagents;

    let turn_ctx = TurnCtx {
        sampler,
        sampler_events,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat,
        bridge: built.bridge,
        permission,
        cwd,
        provider_scope: boot.state.provider_scope,
        policy: wiring.policy,
        events: event_tx,
        max_turns: boot.max_turns,
        rewind,
        compact: CompactPolicy::new(),
        extensions,
        cmd_tx: mpsc::unbounded_channel().0,
        inject_pause: TurnCtx::idle_inject_pause(),
        accepts_images: boot.state.accepts_images,
        routes: boot.routes,
        default_thinking_level: boot.default_thinking_level,
        route_name: boot.state.route_name,
        reasoning: boot.state.reasoning,
        thinking_level: Arc::new(Mutex::new(boot.state.thinking)),
        thinking_map: boot.state.thinking_map,
        sampling_blocked: boot.sampling_blocked,
        startup_route: boot.startup_route,
        live_route: boot.live_route,
        rewind_test_hold: TurnCtx::idle_rewind_hold(),
        steer_note: INTERJECTION_NOTE,
        resume_queue_after_cancel: false,
        changes,
        executor_session_id,
        change_turn: TurnCtx::idle_change_turn(),
        background_task_auto_wake: wiring.background_task_auto_wake,
        tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: wiring.inbox_drainer,
        current_turn_id: TurnCtx::idle_current_turn_id(),
        live_root_policy,
        caller_taint,
        event_correlation: None,
    };
    let origins = wiring.subagent_origins.clone();
    let mut prepared = session::prepare_session(
        built.agent,
        turn_ctx,
        event_rx,
        mcp_servers,
        None,
        subagents_enabled,
        origins,
    );
    prepared.set_subagent_tree_config(root_wait_bounds, root_max_resident);
    prepared
}

pub(crate) struct LoadedChildChat {
    agent: Agent,
    chat: ChatStateHandle,
    bridge: Arc<ToolBridge>,
}

pub(crate) async fn load_child_chat(
    config: &ChildSessionConfig,
    session_path: PathBuf,
    file_op_lock: FileOpLock,
    reload: bool,
) -> Result<LoadedChildChat, HostError> {
    let bridge = Arc::new(ToolBridge::mvp().with_file_op_lock(file_op_lock));
    let agent = AgentBuilder::new(config.cwd.clone(), config.definition.clone())
        .tools(bridge.clone())
        .delegation_prompt_mode(DelegationPromptMode::Child)
        .build();
    let chat = if reload {
        ChatStateHandle::load_with_environment(
            session_path,
            agent.system_prompt.clone(),
            Some(agent.environment_context.clone()),
        )
        .await?
    } else {
        ChatStateHandle::spawn_with_environment(
            session_path,
            agent.system_prompt.clone(),
            Some(agent.environment_context.clone()),
        )
        .await?
    };
    Ok(LoadedChildChat {
        agent,
        chat,
        bridge,
    })
}

pub(crate) async fn load_child_chat_v2(
    config: &mut ChildSessionConfig,
    session_path: PathBuf,
    file_op_lock: FileOpLock,
    reload: bool,
    agent_path: &str,
    role_catalog: &RoleCatalog,
    child_control_slot: Option<Arc<dyn AgentControl>>,
) -> Result<LoadedChildChat, HostError> {
    let (agent, bridge) = subagent_fork::build_child_tool_bridge_and_agent(
        config,
        file_op_lock,
        agent_path,
        role_catalog,
        child_control_slot,
    );
    let initial_items = config.initial_items.take();
    let chat = if reload {
        ChatStateHandle::load_with_environment(
            session_path,
            agent.system_prompt.clone(),
            Some(agent.environment_context.clone()),
        )
        .await?
    } else if let Some(items) = initial_items {
        ChatStateHandle::spawn_forked(session_path, items).await?
    } else {
        ChatStateHandle::spawn_with_environment(
            session_path,
            agent.system_prompt.clone(),
            Some(agent.environment_context.clone()),
        )
        .await?
    };
    Ok(LoadedChildChat {
        agent,
        chat,
        bridge,
    })
}

pub(crate) struct ChildSessionV2Wiring {
    pub changes: Option<Arc<crate::ChangesLedger>>,
    pub inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
    pub live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    pub caller_taint: Option<Arc<CallerTaintSession>>,
    pub event_correlation: Option<AgentEventCorrelation>,
    pub task_log_limit_bytes: Option<u64>,
    pub session_log_limit_bytes: Option<u64>,
}

pub(crate) fn finish_child_session(
    config: ChildSessionConfig,
    loaded: LoadedChildChat,
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    provider_scope: ProviderScope,
    changes: Option<Arc<crate::ChangesLedger>>,
) -> SessionHandle {
    finish_child_session_inner(
        config,
        loaded,
        sampler,
        permission,
        provider_scope,
        ChildSessionV2Wiring {
            changes,
            inbox_drainer: None,
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            task_log_limit_bytes: None,
            session_log_limit_bytes: None,
        },
        false,
        false,
    )
}

pub(crate) fn finish_child_session_v2(
    config: ChildSessionConfig,
    loaded: LoadedChildChat,
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    provider_scope: ProviderScope,
    v2: ChildSessionV2Wiring,
) -> SessionHandle {
    let subagents_enabled = config.reload_spec.can_delegate
        && V2_AGENT_COORDINATION_TOOLS
            .iter()
            .any(|name| config.effective_tool_scope.allows(name));
    finish_child_session_inner(
        config,
        loaded,
        sampler,
        permission,
        provider_scope,
        v2,
        subagents_enabled,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_child_session_inner(
    mut config: ChildSessionConfig,
    loaded: LoadedChildChat,
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    provider_scope: ProviderScope,
    v2: ChildSessionV2Wiring,
    subagents_enabled: bool,
    is_v2: bool,
) -> SessionHandle {
    let LoadedChildChat {
        agent,
        chat,
        bridge,
    } = loaded;
    sampler.set_auto_compact_threshold_percent(config.auto_compact_threshold_percent);
    let sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
    let (event_tx, event_rx) = session_event_channel();
    let rewind = Arc::new(
        RewindState::new(chat.path()).with_writable_roots(config.policy.writable_roots.clone()),
    );
    let mcp_servers = std::mem::take(&mut config.mcp_servers);
    let runtime = ExtensionRuntime::new(
        mcp_servers.clone(),
        config.cwd.clone(),
        config.skills.clone(),
        config.discovery_roots.user_dir.clone(),
        config.discovery_roots.home.clone(),
        config.discovery_roots.config_dir.clone(),
    );
    let extensions = match &runtime.mcp {
        Some(mcp) => ExtensionOps::from_runtime(Arc::clone(mcp)),
        None => ExtensionOps::disabled(),
    };
    extensions.configure_skills(
        config.skills.clone(),
        config.discovery_roots.clone(),
        Arc::clone(&runtime.skills),
    );
    extensions.publish_skills(&bridge);
    let live_route = Arc::new(Mutex::new(config.route.clone()));
    let executor_session_id = session_stem(&chat.path());
    let log_config = tools::TaskLogConfig {
        task_limit_bytes: v2
            .task_log_limit_bytes
            .unwrap_or(tools::DEFAULT_TASK_LIMIT_BYTES),
        session_limit_bytes: v2
            .session_log_limit_bytes
            .unwrap_or(tools::DEFAULT_SESSION_LIMIT_BYTES),
        writer_queue_capacity: tools::DEFAULT_WRITER_QUEUE_CAPACITY,
    };
    let store = open_task_log_store(&chat, log_config, &event_tx);
    bridge.tasks.set_log_store(store);
    bridge.bind_owner_session_id(executor_session_id.clone());
    let routes = if config.routes.is_empty() {
        vec![config.route.clone()]
    } else {
        config.routes.clone()
    };

    let turn_ctx = TurnCtx {
        sampler,
        sampler_events,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat,
        bridge,
        permission,
        cwd: config.cwd.clone(),
        provider_scope,
        policy: config.policy.clone(),
        events: event_tx,
        max_turns: Some(if is_v2 { 100 } else { config.max_turns }),
        rewind,
        compact: CompactPolicy::new(),
        extensions,
        cmd_tx: mpsc::unbounded_channel().0,
        inject_pause: TurnCtx::idle_inject_pause(),
        accepts_images: config.route.endpoint.accepts_images,
        routes,
        default_thinking_level: config.thinking_level.unwrap_or(ThinkingLevel::Medium),
        route_name: config.route.route_name.clone(),
        reasoning: config.route.reasoning,
        thinking_level: Arc::new(Mutex::new(config.thinking_level)),
        thinking_map: config.route.thinking_map.clone(),
        sampling_blocked: false,
        startup_route: Some(config.route.clone()),
        live_route: Some(Arc::clone(&live_route)),
        rewind_test_hold: TurnCtx::idle_rewind_hold(),
        steer_note: SUBAGENT_FOLLOWUP_NOTE,
        resume_queue_after_cancel: true,
        changes: v2.changes,
        executor_session_id,
        change_turn: TurnCtx::idle_change_turn(),
        background_task_auto_wake: false,
        tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: v2.inbox_drainer,
        current_turn_id: TurnCtx::idle_current_turn_id(),
        live_root_policy: v2.live_root_policy,
        caller_taint: v2.caller_taint,
        event_correlation: v2.event_correlation,
    };
    session::spawn(
        agent,
        turn_ctx,
        event_rx,
        mcp_servers,
        Some(config.reload_spec),
        subagents_enabled,
    )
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
        let auto_compact = sampler.auto_compact_threshold_percent;
        let sampler_config = match &wiring.active_route {
            Some(active) => {
                sampler_config_from_route(active, auto_compact).map_err(HostError::Resume)?
            }
            None => sampler,
        };
        wiring.provider_scope = sampler_config.provider_scope.clone();
        let cwd = tokio::fs::canonicalize(cwd).await?;
        let assemble = wiring.subagents_enabled && wiring.child_config_resolver.is_some();
        let slot = assemble.then(AgentControlSlot::new);
        let root_drainer_slot = assemble.then(AgentInboxDrainerSlot::new);
        if let Some(ref drainer) = root_drainer_slot {
            if wiring.inbox_drainer.is_none() {
                wiring.inbox_drainer = Some(Arc::clone(drainer) as Arc<dyn AgentInboxDrainer>);
            }
        }
        let built = build_agent_and_bridge_v2(cwd.clone(), definition, &wiring, slot.clone());
        let resuming = resume_path.is_some();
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
        if !resuming {
            write_new_session_route(&chat, &wiring).await?;
        }
        let sampler = match take_sampler_override(&wiring) {
            Some(handle) => {
                handle.set_auto_compact_threshold_percent(
                    sampler_config.auto_compact_threshold_percent,
                );
                if let Some(active) = &wiring.active_route {
                    handle
                        .update_endpoint(active.endpoint.clone())
                        .map_err(HostError::Resume)?;
                }
                handle
            }
            None => SamplerHandle::spawn(sampler_config),
        };
        let mut boot = session_boot(&sampler, &wiring, max_turns);
        if resuming {
            let items = chat.items().await?;
            let recorded = last_route(&items);
            let bind = bind_recorded_route(
                &sampler,
                &wiring.routes,
                wiring.startup_route.as_ref(),
                recorded.as_ref(),
                wiring.default_thinking_level,
                boot.state.clone(),
            );
            boot.state = bind.state;
            boot.sampling_blocked = bind.sampling_blocked;
            boot.notices = bind.notices;
            if !bind.sampling_blocked {
                publish_in_effect(
                    &wiring.live_route,
                    &wiring.routes,
                    wiring.startup_route.as_ref(),
                    &boot.state,
                    in_effect_endpoint(&sampler, boot.state.accepts_images),
                );
            }
        }
        let loaded = if assemble {
            let resolver = wiring
                .child_config_resolver
                .clone()
                .ok_or_else(|| HostError::Resume("child config resolver missing".into()))?;
            let boot = match take_prepared_boot_v2(&wiring) {
                Some(prepared_boot) => prepared_boot,
                None => SubagentBootV2::load(chat.path(), resolver.as_ref())
                    .await
                    .map_err(|err| HostError::Resume(err.to_string()))?,
            };
            Some((resolver, boot))
        } else {
            None
        };
        let session_path = chat.path();
        let parent_id = session_stem(&session_path);
        let changes = Some(if resuming {
            ChangesLedger::open_resume(parent_id, cwd.clone(), session_path).await
        } else {
            ChangesLedger::open_new(parent_id, cwd.clone(), session_path).await
        });
        let prepared = finish_session(
            cwd,
            built,
            SessionHandles {
                sampler,
                chat,
                permission,
            },
            wiring.clone(),
            boot,
            changes,
        );
        if let Some((resolver, subagent_boot)) = loaded {
            let slot =
                slot.ok_or_else(|| HostError::Resume("agent control slot missing".into()))?;
            let drainer = root_drainer_slot
                .ok_or_else(|| HostError::Resume("root inbox drainer slot missing".into()))?;
            bind_agent_tree_manager(
                &prepared.handle,
                &wiring,
                subagent_boot,
                resolver,
                slot,
                drainer,
            )?;
        }
        Ok(session::start_prepared(prepared))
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
        mut wiring: SessionWiring,
        max_turns: Option<u32>,
    ) -> SessionHandle {
        let prepared_boot_v2 = take_prepared_boot_v2(&wiring);
        let prepared_boot_v1 = take_prepared_boot(&wiring);
        let assemble_v2 = wiring.subagents_enabled
            && wiring.child_config_resolver.is_some()
            && prepared_boot_v2.is_some();
        let assemble_v1 = !assemble_v2
            && wiring.subagents_enabled
            && wiring.child_config_resolver.is_some()
            && prepared_boot_v1.is_some();

        let (built, slot_v2, root_drainer_slot, slot_v1) = if assemble_v2 {
            let slot = AgentControlSlot::new();
            let drainer = AgentInboxDrainerSlot::new();
            if wiring.inbox_drainer.is_none() {
                wiring.inbox_drainer = Some(Arc::clone(&drainer) as Arc<dyn AgentInboxDrainer>);
            }
            let built = build_agent_and_bridge_v2(
                cwd.clone(),
                definition,
                &wiring,
                Some(Arc::clone(&slot)),
            );
            (built, Some(slot), Some(drainer), None)
        } else if assemble_v1 {
            let slot = SubagentControlSlot::new();
            let built = build_agent_and_bridge(
                cwd.clone(),
                definition,
                wiring.file_op_lock.clone(),
                DelegationPromptMode::Root,
                Some(Arc::clone(&slot)),
            );
            (built, None, None, Some(slot))
        } else {
            let built = build_agent_and_bridge_v2(cwd.clone(), definition, &wiring, None);
            (built, None, None, None)
        };
        let boot = session_boot(&sampler, &wiring, max_turns);
        let session_path = chat.path();
        let changes = Some(open_changes_blocking(false, &cwd, &session_path));
        let prepared = finish_session(
            cwd,
            built,
            SessionHandles {
                sampler,
                chat,
                permission,
            },
            wiring.clone(),
            boot,
            changes,
        );
        if assemble_v2 {
            if let (Some(subagent_boot), Some(resolver), Some(slot), Some(drainer)) = (
                prepared_boot_v2,
                wiring.child_config_resolver.clone(),
                slot_v2,
                root_drainer_slot,
            ) {
                if bind_agent_tree_manager(
                    &prepared.handle,
                    &wiring,
                    subagent_boot,
                    resolver,
                    slot,
                    drainer,
                )
                .is_err()
                {
                    return prepared.handle;
                }
            }
        } else if assemble_v1 {
            if let (Some(subagent_boot), Some(resolver), Some(slot)) =
                (prepared_boot_v1, wiring.child_config_resolver.clone(), slot_v1)
            {
                if bind_subagent_manager(&prepared.handle, &wiring, subagent_boot, resolver, slot)
                    .is_err()
                {
                    // Drop the mailbox with the rest of `prepared`. The returned
                    // handle's command channel is closed, so a prompt fails now.
                    return prepared.handle;
                }
            }
        }
        session::start_prepared(prepared)
    }
}

fn take_sampler_override(wiring: &SessionWiring) -> Option<SamplerHandle> {
    wiring
        .sampler_override
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn take_prepared_boot(wiring: &SessionWiring) -> Option<SubagentBoot> {
    wiring
        .prepared_subagent_boot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn take_prepared_boot_v2(wiring: &SessionWiring) -> Option<SubagentBootV2> {
    wiring
        .prepared_subagent_boot_v2
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn build_child_factory_from_wiring(
    handle: &SessionHandle,
    wiring: &SessionWiring,
    sessions_dir: PathBuf,
) -> ChildSessionFactory {
    let mut factory = ChildSessionFactory::new(handle.permission(), sessions_dir)
        .with_changes_if_absent(handle.changes_ledger())
        .with_task_log_limits(wiring.task_log_limit_bytes, wiring.session_log_limit_bytes);
    if let Some(make) = wiring.child_sampler_factory.clone() {
        factory = factory.with_sampler_factory(move |config| make(config));
    }
    if let Some(observe) = wiring.child_observer.clone() {
        factory = factory.on_created(move |child| observe(child));
    }
    factory
}

fn bind_agent_tree_manager(
    handle: &SessionHandle,
    wiring: &SessionWiring,
    boot: SubagentBootV2,
    resolver: Arc<dyn ChildConfigResolver>,
    slot: Arc<AgentControlSlot>,
    root_drainer_slot: Arc<AgentInboxDrainerSlot>,
) -> Result<(), HostError> {
    if wiring.fail_subagent_bind {
        return Err(HostError::Resume("subagent bind failed".into()));
    }
    let sessions_dir = boot.sessions_dir();
    let factory = build_child_factory_from_wiring(handle, wiring, sessions_dir);
    let manager = AgentTreeManager::new(
        handle,
        factory,
        boot,
        resolver,
        AgentTreeManagerConfig {
            role_catalog: wiring.role_catalog.clone(),
            default_thinking_level: wiring.default_thinking_level,
            max_resident_subagents: wiring.max_resident_subagents,
            wait_bounds: wiring.wait_bounds,
        },
    );
    root_drainer_slot.bind(manager.drainer_for_session(&handle.session_id()));
    let control = crate::subagents::root_control(&manager) as Arc<dyn AgentControl>;
    slot.bind(control)
        .map_err(|err| HostError::Resume(err.to_string()))?;
    Ok(())
}

fn bind_subagent_manager(
    handle: &SessionHandle,
    wiring: &SessionWiring,
    boot: SubagentBoot,
    resolver: Arc<dyn ChildConfigResolver>,
    slot: Arc<SubagentControlSlot>,
) -> Result<(), HostError> {
    if wiring.fail_subagent_bind {
        return Err(HostError::Resume("subagent bind failed".into()));
    }
    let parent = SubagentParent::from_session(handle, resolver)
        .map_err(|err| HostError::Resume(err.to_string()))?;
    let sessions_dir = boot.sessions_dir();
    let factory = build_child_factory_from_wiring(handle, wiring, sessions_dir);
    let manager = SubagentManager::new(parent, factory, boot);
    slot.bind(Arc::new(manager) as Arc<dyn SubagentControl>)
        .map_err(|err| HostError::Resume(err.to_string()))?;
    Ok(())
}

fn session_boot(
    sampler: &SamplerHandle,
    wiring: &SessionWiring,
    max_turns: Option<u32>,
) -> SessionBoot {
    let state = match &wiring.active_route {
        Some(route) => memory_from_parts(
            route.route_name.clone(),
            wiring.provider_scope.clone(),
            route.endpoint.accepts_images,
            route.reasoning,
            thinking_for_snapshot(route, wiring.default_thinking_level),
            route.thinking_map.clone(),
        ),
        None => memory_from_parts(
            String::new(),
            wiring.provider_scope.clone(),
            sampler.accepts_images(),
            false,
            None,
            BTreeMap::new(),
        ),
    };
    SessionBoot {
        state,
        routes: wiring.routes.clone(),
        default_thinking_level: wiring.default_thinking_level,
        startup_route: wiring.startup_route.clone(),
        live_route: wiring.live_route.clone(),
        sampling_blocked: false,
        notices: Vec::new(),
        max_turns,
    }
}

async fn write_new_session_route(
    chat: &ChatStateHandle,
    wiring: &SessionWiring,
) -> Result<(), HostError> {
    if !wiring.persist_new_route {
        return Ok(());
    }
    let Some(active) = &wiring.active_route else {
        return Ok(());
    };
    if active.route_name.is_empty() || active.model_id.is_empty() {
        return Ok(());
    }
    let thinking = thinking_for_snapshot(active, wiring.default_thinking_level);
    chat.append_route(RouteItem {
        provider: active.route_name.clone(),
        model: active.model_id.clone(),
        thinking,
    })
    .await?;
    Ok(())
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
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: true,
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
        let built = build_agent_and_bridge(
            std::env::temp_dir(),
            AgentDefinition::builtin(),
            None,
            DelegationPromptMode::Disabled,
            None,
        );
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

    #[tokio::test]
    async fn disabled_subagents_restricted_scope_aligns_prompt_capabilities_and_tools() {
        let scope = ToolScope::AllowSet(BTreeSet::from([
            "read_file".to_string(),
            "grep".to_string(),
            "bash".to_string(),
        ]));
        let wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "caller-scope",
            "grok-4",
        ))
        .with_subagents(false)
        .with_tool_scope(scope)
        .with_can_background_bash(false);

        let built = build_agent_and_bridge_v2(
            std::env::temp_dir(),
            AgentDefinition::builtin(),
            &wiring,
            None,
        );
        let registered: BTreeSet<String> = built
            .bridge
            .tool_definitions()
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(
            registered,
            BTreeSet::from(["read_file".to_string(), "grep".to_string(), "bash".to_string()])
        );
        assert!(!built.bridge.can_background_bash());
        let sys = &built.agent.system_prompt;
        assert!(sys.contains("## Agent Capabilities"));
        assert!(sys.contains("foreground-only execution (background execution disabled)"));
        assert!(!sys.contains("write_file"));
        assert!(!sys.contains("get_task_output"));
        assert!(!sys.contains("kill_task"));
        assert!(!sys.contains("block_until_ms"));
        assert!(!sys.contains("# Multi-Agent Coordination (V2)"));
        assert!(!sys.contains("spawn_agent"));
        assert!(sys.contains("- Available roles: (none)"));
        assert!(!sys.contains("`worker`:"));

        // Also exercise AgentHost::new_session_with_max_turns with subagents_enabled = false.
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let sampler = unused_sampler(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "caller-scope",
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
        .expect("disabled subagents restricted session should spawn");
        assert!(handle.agent_control().is_none());
        let snap_tools: BTreeSet<String> = handle
            .snapshot_for_fork()
            .await
            .unwrap()
            .child_config
            .effective_tool_scope
            .allows("write_file")
            .then(|| "write_file".to_string())
            .into_iter()
            .collect();
        assert!(snap_tools.is_empty());
        assert!(!handle.snapshot_for_fork().await.unwrap().child_config.can_background_bash);
        handle.shutdown().await.unwrap();
    }
}
