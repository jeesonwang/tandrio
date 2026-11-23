use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::extensions::ExtensionRuntime;
use crate::session::{
    self, bind_recorded_route, in_effect_endpoint, last_route, memory_from_parts,
    publish_in_effect, sampler_config_from_route, session_event_channel, thinking_for_snapshot,
    ChangesLedger, CompactPolicy, EventDeliveryPolicy, ExtensionOps, RewindState, RouteMemoryState,
    RouteSnapshot, SessionEvent, SessionHandle, TurnCtx, INTERJECTION_NOTE, SUBAGENT_FOLLOWUP_NOTE,
};
use agent::{Agent, AgentBuilder, AgentDefinition, DelegationPromptMode, PermissionMode};
use chat::ChatStateHandle;
use mcp::{McpInteractionHandler, McpRuntime, McpRuntimeBinding, McpServerConfig};
use protocol::{ProviderScope, RouteItem, ThinkingLevel, WorkspaceIdentity};
use sampler::{SamplerConfig, SamplerHandle};
use skills::{DiscoveryRoots, DiscoverySource, SkillsConfig};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, FileBackend, FileOpLock, NativeCommandBackend, NativeFileBackend,
    PermissionHandle, SessionPolicy, SubagentControl, ToolBridge,
};

use crate::subagents::{
    ChildConfigResolver, ChildSamplerFactory, ChildSessionConfig, ChildSessionFactory,
    ChildSessionObserver, SubagentBoot, SubagentControlSlot, SubagentManager, SubagentOrigins,
    SubagentParent,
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
pub struct ToolBackends {
    pub files: Arc<dyn FileBackend>,
    pub commands: Arc<dyn tools::CommandBackend>,
    pub discovery_files: Arc<dyn FileBackend>,
}

#[derive(Clone)]
pub struct SessionInheritance {
    pub workspace: WorkspaceIdentity,
    /// Explicit session read scope. None is unconfirmed; workspace may be a legacy fallback.
    /// Each path still requires the applicable permission and backend checks.
    pub authorized_workspace: Option<WorkspaceIdentity>,
    pub backends: ToolBackends,
    pub budget: Option<Arc<protocol::ContentBudget>>,
    pub discovery: Option<Arc<dyn DiscoverySource>>,
    pub interaction: Option<Arc<dyn tools::interaction::InteractionHandle>>,
}

#[derive(Clone)]
pub struct SessionWiring {
    resident_budget: Option<Arc<protocol::ContentBudget>>,
    pub provider_scope: ProviderScope,
    pub policy: SessionPolicy,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    mcp_bindings: Vec<McpRuntimeBinding>,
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
    file_op_lock: Option<FileOpLock>,
    child_config_resolver: Option<Arc<dyn ChildConfigResolver>>,
    subagent_origins: SubagentOrigins,
    child_sampler_factory: Option<ChildSamplerFactory>,
    child_turn_admission: Option<crate::session::ChildTurnAdmission>,
    child_observer: Option<ChildSessionObserver>,
    sampler_override: Arc<Mutex<Option<SamplerHandle>>>,
    prepared_subagent_boot: Arc<Mutex<Option<SubagentBoot>>>,
    /// Test seam. Production startup leaves this false.
    fail_subagent_bind: bool,
    delivery_policy: EventDeliveryPolicy,
    workspace: Option<WorkspaceIdentity>,
    authorized_workspace: Option<WorkspaceIdentity>,
    backends: Option<ToolBackends>,
    storage: Option<chat::SessionStorageLayout>,
    interaction: Option<Arc<dyn tools::interaction::InteractionHandle>>,
    mcp_interaction: Option<Arc<dyn McpInteractionHandler>>,
    sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    disabled_providers: Option<Arc<crate::session::DisabledProviderReader>>,
}

impl SessionWiring {
    pub fn with_resident_budget(mut self, budget: Arc<protocol::ContentBudget>) -> Self {
        self.resident_budget = Some(budget);
        self
    }

    pub fn new(provider_scope: ProviderScope) -> Self {
        Self {
            resident_budget: None,
            provider_scope,
            policy: SessionPolicy::default(),
            mcp_servers: BTreeMap::new(),
            mcp_bindings: Vec::new(),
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
            file_op_lock: None,
            child_config_resolver: None,
            subagent_origins: SubagentOrigins::default(),
            child_sampler_factory: None,
            child_turn_admission: None,
            child_observer: None,
            sampler_override: Arc::new(Mutex::new(None)),
            prepared_subagent_boot: Arc::new(Mutex::new(None)),
            fail_subagent_bind: false,
            delivery_policy: EventDeliveryPolicy::Native,
            workspace: None,
            authorized_workspace: None,
            backends: None,
            storage: None,
            interaction: None,
            mcp_interaction: None,
            sampling_access: None,
            disabled_providers: None,
        }
    }

    pub fn with_sampling_access(mut self, access: Arc<dyn sampler::SamplingAccess>) -> Self {
        self.sampling_access = Some(access);
        self
    }

    pub fn with_disabled_providers<F>(mut self, providers: F) -> Self
    where
        F: Fn(&mut dyn FnMut(&std::collections::BTreeSet<String>)) + Send + Sync + 'static,
    {
        self.disabled_providers = Some(Arc::new(providers));
        self
    }

    pub fn with_mcp_interaction(mut self, interaction: Arc<dyn McpInteractionHandler>) -> Self {
        self.mcp_interaction = Some(interaction);
        self
    }

    pub fn with_interaction(
        mut self,
        interaction: Arc<dyn tools::interaction::InteractionHandle>,
    ) -> Self {
        self.interaction = Some(interaction);
        self
    }

    pub fn with_backends(mut self, workspace: WorkspaceIdentity, backends: ToolBackends) -> Self {
        self.authorized_workspace = Some(workspace.clone());
        self.workspace = Some(workspace);
        self.backends = Some(backends);
        self
    }

    pub fn with_storage(mut self, layout: chat::SessionStorageLayout) -> Self {
        self.storage = Some(layout);
        self
    }

    pub fn backends(&self) -> Option<&ToolBackends> {
        self.backends.as_ref()
    }

    pub fn workspace(&self) -> Option<&WorkspaceIdentity> {
        self.workspace.as_ref()
    }

    pub fn with_delivery_policy(mut self, policy: EventDeliveryPolicy) -> Self {
        self.delivery_policy = policy;
        self
    }

    pub fn with_child_config_resolver(mut self, resolver: Arc<dyn ChildConfigResolver>) -> Self {
        self.child_config_resolver = Some(resolver);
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

    pub fn with_child_turn_admission<F>(mut self, check: F) -> Self
    where
        F: Fn(&ProviderScope) -> Result<(), String> + Send + Sync + 'static,
    {
        self.child_turn_admission = Some(Arc::new(check));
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

    /// Session-scoped transports supplied by the host (for example MCP over ACP).
    pub fn with_mcp_bindings(mut self, bindings: Vec<McpRuntimeBinding>) -> Self {
        self.mcp_bindings = bindings;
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

struct AgentBuild<'a> {
    cwd: PathBuf,
    definition: AgentDefinition,
    file_op_lock: Option<FileOpLock>,
    delegation: DelegationPromptMode,
    subagent_slot: Option<Arc<SubagentControlSlot>>,
    backends: Option<&'a ToolBackends>,
    agents_text: Option<String>,
    agent_paths: Option<(Vec<PathBuf>, Option<PathBuf>, Vec<PathBuf>)>,
    remote_workspace: bool,
}

fn build_agent_and_bridge(input: AgentBuild<'_>) -> BuiltTools {
    let AgentBuild {
        cwd,
        definition,
        file_op_lock,
        delegation,
        subagent_slot,
        backends,
        agents_text,
        agent_paths,
        remote_workspace,
    } = input;
    let commands = backends
        .map(|backends| Arc::clone(&backends.commands))
        .unwrap_or_else(|| Arc::new(NativeCommandBackend::new()) as Arc<dyn tools::CommandBackend>);
    let files = backends.map(|backends| Arc::clone(&backends.files));
    let lock = file_op_lock.unwrap_or_else(|| {
        let authority = files
            .as_ref()
            .map(|files| files.authority())
            .unwrap_or_else(|| "native".into());
        workspace_mutations().lock_for(&authority)
    });
    let mut bridge = ToolBridge::mvp_with(files, commands, lock);
    if let Some(slot) = subagent_slot {
        bridge.register_subagents(slot as Arc<dyn SubagentControl>);
    }
    let bridge = Arc::new(bridge);
    let mut builder = AgentBuilder::new(cwd, definition)
        .tools(bridge.clone())
        .delegation_prompt_mode(delegation);
    if remote_workspace {
        builder = builder.with_remote_workspace();
    }
    if let Some(text) = agents_text {
        builder = builder.with_agents_text(text);
    }
    if let Some((paths, git_root, chain)) = agent_paths {
        builder = builder.with_agent_paths(paths, git_root, chain);
    }
    let agent = builder.build();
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

struct SessionRuntime {
    sampler: SamplerHandle,
    chat: ChatStateHandle,
    permission: Arc<dyn PermissionHandle>,
}

fn finish_session(
    cwd: PathBuf,
    built: BuiltTools,
    runtime: SessionRuntime,
    wiring: SessionWiring,
    boot: SessionBoot,
    changes: Option<Arc<crate::ChangesLedger>>,
) -> crate::session::PreparedSession {
    let SessionRuntime {
        sampler,
        chat,
        permission,
    } = runtime;
    match built.agent.definition.permission_mode {
        PermissionMode::BypassPermissions => permission.set_bypass(true),
        PermissionMode::AcceptEdits => permission.set_accept_edits(true),
        PermissionMode::Default => {}
    }
    let sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
    let executor_session_id = session_stem(&chat.path());
    let (event_tx, event_rx) = session_event_channel();
    if let Some(budget) = wiring.delivery_policy.budget() {
        sampler.set_content_budget(Some(Arc::clone(budget)));
        event_tx.bind_identity(&executor_session_id, &executor_session_id, &chat.path(), 0);
    }
    if let EventDeliveryPolicy::ReliablePrepared(_, admission) = &wiring.delivery_policy {
        let _ = admission.set_presentation_root(&chat.path(), &executor_session_id);
    }
    let event_tx = event_tx.with_policy(wiring.delivery_policy.clone());
    for text in boot.notices {
        let _ = event_tx.send(SessionEvent::Notice { text });
    }
    let rewind = Arc::new(
        RewindState::new(chat.path()).with_writable_roots(wiring.policy.writable_roots.clone()),
    );
    let subagents_enabled = wiring.subagents_enabled;
    let mcp_servers = wiring.mcp_servers.clone();
    let extensions = {
        let explicit_discovery = wiring.backends.as_ref().is_some_and(|backends| {
            crate::discovery_backend::uses_explicit_discovery(backends.discovery_files.as_ref())
        });
        let mut runtime = if explicit_discovery {
            ExtensionRuntime::without_skill_scan(
                wiring.mcp_servers,
                cwd.clone(),
                wiring.skills,
                wiring.skill_user_dir,
                wiring.skill_home,
                wiring.skill_config_dir,
            )
        } else {
            ExtensionRuntime::new(
                wiring.mcp_servers,
                cwd.clone(),
                wiring.skills,
                wiring.skill_user_dir,
                wiring.skill_home,
                wiring.skill_config_dir,
            )
        };
        if runtime.mcp.is_some() || !wiring.mcp_bindings.is_empty() {
            let injected_names: std::collections::HashSet<_> = wiring
                .mcp_bindings
                .iter()
                .map(|binding| binding.config.name.clone())
                .collect();
            let mut bindings: Vec<_> = mcp_servers
                .values()
                .filter(|config| !injected_names.contains(&config.name))
                .map(|config| McpRuntimeBinding {
                    config: config.clone(),
                    role: config.role,
                    transport: None,
                })
                .collect();
            bindings.extend(wiring.mcp_bindings);
            runtime.mcp = Some(Arc::new(McpRuntime::from_bindings(
                executor_session_id.clone(),
                bindings,
                cwd.clone(),
            )));
        }
        if let Some(handler) = wiring.mcp_interaction.clone() {
            if let Some(mcp) = &runtime.mcp {
                mcp.set_interaction(handler);
            }
        }
        let ops = match runtime.mcp {
            Some(mcp) => ExtensionOps::from_runtime(mcp),
            None => wiring.extension_ops,
        };
        ops.configure_skills(
            runtime.skills_config,
            runtime.discovery_roots,
            Arc::clone(&runtime.skills),
        );
        if !explicit_discovery {
            ops.publish_skills(&built.bridge);
        }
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
        workspace: wiring.authorized_workspace.clone(),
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
    };
    let origins = wiring.subagent_origins.clone();
    session::prepare_session(
        built.agent,
        turn_ctx,
        event_rx,
        mcp_servers,
        None,
        subagents_enabled,
        origins,
    )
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
    inherited: Option<SessionInheritance>,
    bootstrap_started: Option<&std::sync::atomic::AtomicBool>,
) -> Result<LoadedChildChat, HostError> {
    let bridge = match &inherited {
        Some(inherited) => ToolBridge::mvp_with(
            Some(Arc::clone(&inherited.backends.files)),
            Arc::clone(&inherited.backends.commands),
            file_op_lock,
        ),
        None => ToolBridge::mvp().with_file_op_lock(file_op_lock),
    };
    let mut builder = AgentBuilder::new(config.cwd.clone(), config.definition.clone())
        .tools(Arc::new(bridge))
        .delegation_prompt_mode(DelegationPromptMode::Child);
    if let Some(inherited) = &inherited {
        if !matches!(inherited.workspace.namespace(), "native" | "local") {
            builder = builder.with_remote_workspace();
        }
        if crate::discovery_backend::uses_explicit_discovery(
            inherited.backends.discovery_files.as_ref(),
        ) {
            let workspace = inherited.authorized_workspace.as_ref().ok_or_else(|| {
                HostError::Resume("remote discovery requires an authorized workspace".into())
            })?;
            if !config.cwd.is_absolute()
                || !workspace.roots().iter().any(|root| {
                    protocol::workspace::normalize_lexically(&config.cwd).starts_with(root)
                })
            {
                return Err(HostError::Resume(
                    "child cwd is outside authorized workspace".into(),
                ));
            }
            let (text, paths, chain) = crate::discovery_backend::read_agents_markdown(
                Arc::clone(&inherited.backends.discovery_files),
                workspace,
                &config.discovery_roots,
                CancellationToken::new(),
            )
            .await;
            builder = builder
                .with_agents_text(text)
                .with_agent_paths(paths, None, chain);
        }
    }
    let agent = builder.build();
    let bridge = Arc::clone(&agent.tools);
    if let Some(interaction) = inherited.as_ref().and_then(|item| item.interaction.clone()) {
        bridge.set_interaction(interaction);
    }
    // No await separates this witness from launching the non-cancellable
    // history bootstrap below. Discovery awaits above remain cancellable.
    if let Some(started) = bootstrap_started {
        started.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    let chat = if reload {
        ChatStateHandle::load_with_environment_budget(
            session_path,
            agent.system_prompt.clone(),
            Some(agent.environment_context.clone()),
            inherited.as_ref().and_then(|value| value.budget.clone()),
        )
        .await?
    } else {
        ChatStateHandle::spawn_with_environment_budget(
            session_path,
            agent.system_prompt.clone(),
            Some(agent.environment_context.clone()),
            inherited.as_ref().and_then(|value| value.budget.clone()),
        )
        .await?
    };
    Ok(LoadedChildChat {
        agent,
        chat,
        bridge,
    })
}

pub(crate) struct ChildSessionRuntime {
    pub sampler: SamplerHandle,
    pub permission: Arc<dyn PermissionHandle>,
    pub provider_scope: ProviderScope,
}

pub(crate) fn finish_child_session(
    mut config: ChildSessionConfig,
    loaded: LoadedChildChat,
    runtime: ChildSessionRuntime,
    changes: Option<Arc<crate::ChangesLedger>>,
    delivery: EventDeliveryPolicy,
    inherited: Option<SessionInheritance>,
) -> SessionHandle {
    let ChildSessionRuntime {
        sampler,
        permission,
        provider_scope,
    } = runtime;
    let LoadedChildChat {
        agent,
        chat,
        bridge,
    } = loaded;
    sampler.set_auto_compact_threshold_percent(config.auto_compact_threshold_percent);
    let inherited_budget = inherited
        .as_ref()
        .and_then(|inherited| inherited.budget.clone());
    let delivery = match (&delivery, inherited_budget.clone()) {
        (EventDeliveryPolicy::Reliable(_), Some(budget)) => EventDeliveryPolicy::Reliable(budget),
        _ => delivery,
    };
    if let Some(budget) = delivery.budget() {
        sampler.set_content_budget(Some(Arc::clone(budget)));
    }
    let sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
    let (event_tx, event_rx) = session_event_channel();
    if delivery.budget().is_some() {
        let native = session_stem(&chat.path());
        event_tx.bind_identity(&native, &native, &chat.path(), 0);
    }
    if let EventDeliveryPolicy::ReliablePrepared(_, admission) = &delivery {
        let _ = admission.set_presentation_root(&chat.path(), &session_stem(&chat.path()));
    }
    let event_tx = event_tx.with_policy(delivery.clone());
    let rewind = Arc::new(
        RewindState::new(chat.path()).with_writable_roots(config.policy.writable_roots.clone()),
    );
    let mcp_servers = std::mem::take(&mut config.mcp_servers);
    let explicit_discovery = inherited.as_ref().is_some_and(|inherited| {
        crate::discovery_backend::uses_explicit_discovery(
            inherited.backends.discovery_files.as_ref(),
        )
    });
    let runtime = if explicit_discovery {
        ExtensionRuntime::without_skill_scan(
            mcp_servers.clone(),
            config.cwd.clone(),
            config.skills.clone(),
            config.discovery_roots.user_dir.clone(),
            config.discovery_roots.home.clone(),
            config.discovery_roots.config_dir.clone(),
        )
    } else {
        ExtensionRuntime::new(
            mcp_servers.clone(),
            config.cwd.clone(),
            config.skills.clone(),
            config.discovery_roots.user_dir.clone(),
            config.discovery_roots.home.clone(),
            config.discovery_roots.config_dir.clone(),
        )
    };
    let extensions = match &runtime.mcp {
        Some(mcp) => ExtensionOps::from_runtime(Arc::clone(mcp)),
        None => ExtensionOps::disabled(),
    };
    extensions.configure_skills(
        config.skills.clone(),
        config.discovery_roots.clone(),
        Arc::clone(&runtime.skills),
    );
    if !explicit_discovery {
        extensions.publish_skills(&bridge);
    }
    let live_route = Arc::new(Mutex::new(config.route.clone()));
    let executor_session_id = session_stem(&chat.path());
    let turn_ctx = TurnCtx {
        sampler,
        sampler_events,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat,
        bridge,
        permission,
        cwd: config.cwd.clone(),
        workspace: inherited
            .as_ref()
            .and_then(|item| item.authorized_workspace.clone()),
        provider_scope,
        policy: config.policy.clone(),
        events: event_tx,
        max_turns: Some(config.max_turns),
        rewind,
        compact: CompactPolicy::new(),
        extensions,
        cmd_tx: mpsc::unbounded_channel().0,
        inject_pause: TurnCtx::idle_inject_pause(),
        accepts_images: config.route.endpoint.accepts_images,
        routes: vec![config.route.clone()],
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
        changes,
        executor_session_id,
        change_turn: TurnCtx::idle_change_turn(),
    };
    let mut handle = session::spawn(
        agent,
        turn_ctx,
        event_rx,
        mcp_servers,
        Some(config.reload_spec),
        false,
    );
    if let Some(inherited) = inherited {
        handle = handle.with_workspace(inherited.workspace);
        handle = handle.with_discovery_files(inherited.backends.discovery_files);
        if let Some(budget) = inherited.budget {
            handle = handle.with_budget(budget);
        }
        if let Some(source) = inherited.discovery {
            handle.extensions().set_discovery_source(Some(source));
        }
    }
    if let Some(budget) = delivery.budget() {
        if handle.budget_addr().is_none() {
            handle = handle.with_budget(Arc::clone(budget));
        }
    }
    handle
}

struct SessionWorkspaceScopes {
    workspace: WorkspaceIdentity,
    authorized_workspace: WorkspaceIdentity,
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
        let cwd = tokio::fs::canonicalize(cwd).await?;
        let authorized_workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![])
            .map_err(|err| HostError::Resume(err.to_string()))?;
        let workspace =
            WorkspaceIdentity::new("native".into(), cwd, wiring.policy.writable_roots.clone())
                .map_err(|err| HostError::Resume(err.to_string()))?;
        Self::new_session_in_workspace_with_authorized_scope(
            SessionWorkspaceScopes {
                workspace,
                authorized_workspace,
            },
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
        wiring: SessionWiring,
    ) -> Result<SessionHandle, HostError> {
        let cwd = tokio::fs::canonicalize(cwd).await?;
        let authorized_workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![])
            .map_err(|err| HostError::Resume(err.to_string()))?;
        let workspace =
            WorkspaceIdentity::new("native".into(), cwd, wiring.policy.writable_roots.clone())
                .map_err(|err| HostError::Resume(err.to_string()))?;
        Self::new_session_in_workspace_with_authorized_scope(
            SessionWorkspaceScopes {
                workspace,
                authorized_workspace,
            },
            definition,
            sampler,
            permission,
            resume_path,
            max_turns,
            wiring,
        )
        .await
    }

    pub async fn new_session_in_workspace(
        workspace: WorkspaceIdentity,
        definition: AgentDefinition,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
        max_turns: Option<u32>,
        wiring: SessionWiring,
    ) -> Result<SessionHandle, HostError> {
        let authorized_workspace = workspace.clone();
        Self::new_session_in_workspace_with_authorized_scope(
            SessionWorkspaceScopes {
                workspace,
                authorized_workspace,
            },
            definition,
            sampler,
            permission,
            resume_path,
            max_turns,
            wiring,
        )
        .await
    }

    async fn new_session_in_workspace_with_authorized_scope(
        scopes: SessionWorkspaceScopes,
        definition: AgentDefinition,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
        max_turns: Option<u32>,
        mut wiring: SessionWiring,
    ) -> Result<SessionHandle, HostError> {
        let SessionWorkspaceScopes {
            workspace,
            authorized_workspace,
        } = scopes;
        let remote_workspace = !matches!(workspace.namespace(), "native" | "local");
        wiring.policy.policy = wiring
            .policy
            .policy
            .clone()
            .with_workspace_path_mode(remote_workspace);
        if wiring.backends.is_none() {
            if remote_workspace {
                return Err(HostError::Resume(
                    "remote workspace requires bound backends".into(),
                ));
            }
            wiring = install_native(&workspace, wiring);
        } else {
            wiring.workspace = Some(workspace.clone());
            if wiring.file_op_lock.is_none() {
                let authority = wiring
                    .backends
                    .as_ref()
                    .map(|backends| backends.files.authority())
                    .unwrap_or_else(|| "native".into());
                wiring.file_op_lock = Some(workspace_mutations().lock_for(&authority));
            }
        }
        wiring.authorized_workspace = Some(authorized_workspace);
        let cwd = workspace
            .roots()
            .first()
            .cloned()
            .ok_or_else(|| HostError::Resume("workspace has no root".into()))?;
        let auto_compact = sampler.auto_compact_threshold_percent;
        let sampler_config = match &wiring.active_route {
            Some(active) => {
                sampler_config_from_route(active, auto_compact).map_err(HostError::Resume)?
            }
            None => sampler,
        };
        wiring.provider_scope = sampler_config.provider_scope.clone();
        let assemble = wiring.subagents_enabled && wiring.child_config_resolver.is_some();
        let slot = assemble.then(SubagentControlSlot::new);
        let delegation = if assemble {
            DelegationPromptMode::Root
        } else {
            DelegationPromptMode::Disabled
        };
        let agents = prepare_agents(&wiring, &workspace).await;
        let built = build_agent_and_bridge(AgentBuild {
            cwd: cwd.clone(),
            definition,
            file_op_lock: wiring.file_op_lock.clone(),
            delegation,
            subagent_slot: slot.clone(),
            backends: wiring.backends.as_ref(),
            agents_text: agents.as_ref().map(|(text, _, _, _)| text.clone()),
            agent_paths: agents
                .as_ref()
                .map(|(_, paths, chain, _)| (paths.clone(), None, chain.clone())),
            remote_workspace,
        });
        if let Some(interaction) = wiring.interaction.clone() {
            built.bridge.set_interaction(interaction);
        }
        let resuming = resume_path.is_some();
        let chat = match resume_path {
            Some(path) => ChatStateHandle::load_with_environment_budget(
                path,
                built.agent.system_prompt.clone(),
                Some(built.agent.environment_context.clone()),
                wiring.delivery_policy.budget().cloned(),
            )
            .await
            .map_err(|error| HostError::Resume(error.to_string()))?,
            None => {
                let path = if let Some(layout) = &wiring.storage {
                    chat::create_session(layout, &workspace)?.1
                } else {
                    let home = dirs::home_dir().ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "home directory not found",
                        )
                    })?;
                    let dir = chat::sessions_dir(&home, &cwd)?;
                    chat::ensure_private_session_dir(&dir)?;
                    chat::create_session_file(&dir)?.1
                };
                ChatStateHandle::spawn_with_environment_budget(
                    path,
                    built.agent.system_prompt.clone(),
                    Some(built.agent.environment_context.clone()),
                    wiring.delivery_policy.budget().cloned(),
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
            Some((
                resolver.clone(),
                SubagentBoot::load(chat.path(), resolver.as_ref())
                    .await
                    .map_err(|err| HostError::Resume(err.to_string()))?,
            ))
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
        let mut prepared = finish_session(
            cwd,
            built,
            SessionRuntime {
                sampler,
                chat,
                permission,
            },
            wiring.clone(),
            boot,
            changes,
        );
        prepared.handle = prepared.handle.with_workspace(workspace.clone());
        if let Some(backends) = wiring.backends.clone() {
            prepared.handle = prepared
                .handle
                .with_discovery_files(Arc::clone(&backends.discovery_files));
            if crate::discovery_backend::uses_explicit_discovery(backends.discovery_files.as_ref())
            {
                let mut roots = prepared.handle.extensions().discovery_roots();
                roots.git_root = agents.as_ref().and_then(|(_, _, _, root)| root.clone());
                let config = prepared.handle.extensions().skills_config();
                let catalog = crate::discovery_backend::discover_authorized(
                    Arc::clone(&backends.discovery_files),
                    &roots,
                    &config,
                    CancellationToken::new(),
                )
                .await
                .map_err(HostError::Resume)?;
                let source = Arc::new(crate::discovery_backend::BackendDiscoverySource::new(
                    Arc::clone(&backends.discovery_files),
                    CancellationToken::new(),
                    crate::discovery_backend::startup_owner(),
                ));
                prepared
                    .handle
                    .extensions()
                    .set_discovery_source(Some(source));
                prepared
                    .handle
                    .extensions()
                    .configure_skills(config, roots, Arc::new(catalog));
                if let Some(bridge) = prepared.handle.tool_bridge() {
                    prepared.handle.extensions().publish_skills(&bridge);
                }
            }
        }
        if let Some(budget) = wiring.delivery_policy.budget() {
            prepared.handle = prepared.handle.with_budget(Arc::clone(budget));
        }
        if let Some((resolver, subagent_boot)) = loaded {
            let slot =
                slot.ok_or_else(|| HostError::Resume("subagent control slot missing".into()))?;
            bind_subagent_manager(&prepared.handle, &wiring, subagent_boot, resolver, slot)?;
        }
        install_disabled_providers(&prepared.handle, &wiring);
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
        if let Some(scope) = wiring.authorized_workspace.as_ref() {
            let remote = !matches!(scope.namespace(), "native" | "local");
            let contained = if !cwd.is_absolute() {
                false
            } else if remote {
                let logical = protocol::workspace::normalize_lexically(&cwd);
                scope.roots().iter().any(|root| logical.starts_with(root))
            } else {
                tools::path_within_roots(&cwd, scope.roots())
            };
            if !contained {
                let path = chat.path();
                let session_id = session_stem(&path);
                let (event_tx, event_rx) = session_event_channel();
                if wiring.delivery_policy.budget().is_some() {
                    event_tx.bind_identity(&session_id, &session_id, &path, 0);
                }
                let event_tx = event_tx.with_policy(wiring.delivery_policy.clone());
                let _ = event_tx.send(SessionEvent::Notice {
                    text: "session working directory is outside authorized workspace".into(),
                });
                let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                drop(cmd_rx);
                return SessionHandle::from_parts(
                    cmd_tx, event_rx, session_id, cwd, path, permission,
                );
            }
            wiring.policy.policy = wiring
                .policy
                .policy
                .clone()
                .with_workspace_path_mode(remote);
        }
        let prepared_boot = take_prepared_boot(&wiring);
        let assemble = wiring.subagents_enabled
            && wiring.child_config_resolver.is_some()
            && prepared_boot.is_some();
        let slot = assemble.then(SubagentControlSlot::new);
        let delegation = if assemble {
            DelegationPromptMode::Root
        } else {
            DelegationPromptMode::Disabled
        };
        let built = build_agent_and_bridge(AgentBuild {
            cwd: cwd.clone(),
            definition,
            file_op_lock: wiring.file_op_lock.clone(),
            delegation,
            subagent_slot: slot.clone(),
            backends: wiring.backends.as_ref(),
            agents_text: None,
            agent_paths: None,
            remote_workspace: wiring.workspace.as_ref().map_or_else(
                || wiring.policy.policy.uses_remote_paths(),
                |workspace| !matches!(workspace.namespace(), "native" | "local"),
            ),
        });
        let boot = session_boot(&sampler, &wiring, max_turns);
        let session_path = chat.path();
        let changes = Some(open_changes_blocking(false, &cwd, &session_path));
        let mut prepared = finish_session(
            cwd,
            built,
            SessionRuntime {
                sampler,
                chat,
                permission,
            },
            wiring.clone(),
            boot,
            changes,
        );
        if let Some(backends) = wiring.backends.as_ref() {
            prepared.handle = prepared
                .handle
                .with_discovery_files(Arc::clone(&backends.discovery_files));
        }
        if assemble {
            if let (Some(subagent_boot), Some(resolver), Some(slot)) =
                (prepared_boot, wiring.child_config_resolver.clone(), slot)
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
        install_disabled_providers(&prepared.handle, &wiring);
        session::start_prepared(prepared)
    }
}

fn install_disabled_providers(handle: &SessionHandle, wiring: &SessionWiring) {
    if let Some(providers) = wiring.disabled_providers.clone() {
        handle.hub().set_disabled_providers(providers);
    }
}

fn install_native(workspace: &WorkspaceIdentity, mut wiring: SessionWiring) -> SessionWiring {
    let lock = wiring
        .file_op_lock
        .clone()
        .unwrap_or_else(|| workspace_mutations().lock_for(&"native".into()));
    let files = Arc::new(NativeFileBackend::new(
        workspace.clone(),
        wiring.policy.clone(),
        lock.clone(),
    ));
    wiring.file_op_lock = Some(lock);
    wiring.with_backends(
        workspace.clone(),
        ToolBackends {
            files: files.clone(),
            commands: Arc::new(NativeCommandBackend::new()),
            discovery_files: files,
        },
    )
}

async fn prepare_agents(
    wiring: &SessionWiring,
    workspace: &WorkspaceIdentity,
) -> Option<(String, Vec<PathBuf>, Vec<PathBuf>, Option<PathBuf>)> {
    let backends = wiring.backends.as_ref()?;
    if !crate::discovery_backend::uses_explicit_discovery(backends.discovery_files.as_ref()) {
        return None;
    }
    let cwd = workspace.roots().first().cloned().unwrap_or_default();
    let git_root = crate::discovery_backend::workspace_git_root(
        Arc::clone(&backends.discovery_files),
        workspace,
        &cwd,
        CancellationToken::new(),
    )
    .await;
    let roots = DiscoveryRoots {
        cwd,
        git_root: git_root.clone(),
        user_dir: wiring.skill_user_dir.clone(),
        home: wiring.skill_home.clone(),
        config_dir: wiring.skill_config_dir.clone(),
    };
    let (text, paths, chain) = crate::discovery_backend::read_agents_markdown(
        Arc::clone(&backends.discovery_files),
        workspace,
        &roots,
        CancellationToken::new(),
    )
    .await;
    Some((text, paths, chain, git_root))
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
    let lock = handle.file_op_lock().unwrap_or_default();
    let mut factory = ChildSessionFactory::new(handle.permission(), lock, sessions_dir)
        .with_changes_if_absent(handle.changes_ledger())
        .with_delivery(wiring.delivery_policy.clone())
        .with_resident_budget(wiring.resident_budget.clone());
    if let Some(inherited) = handle.inheritance() {
        factory = factory.with_inherited(inherited);
    }
    if let Some(check) = wiring.child_turn_admission.clone() {
        factory = factory.with_turn_admission(move |scope| check(scope));
    }
    if let Some(providers) = wiring.disabled_providers.clone() {
        factory = factory.with_disabled_providers(providers);
    }
    if let Some(access) = wiring.sampling_access.clone() {
        factory = factory.with_sampling_access(access);
    }
    if let Some(make) = wiring.child_sampler_factory.clone() {
        factory = factory.with_sampler_factory(move |config| make(config));
    }
    if let Some(observe) = wiring.child_observer.clone() {
        factory = factory.on_created(move |child| observe(child));
    }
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
        let built = build_agent_and_bridge(AgentBuild {
            cwd: std::env::temp_dir(),
            definition: AgentDefinition::builtin(),
            file_op_lock: None,
            delegation: DelegationPromptMode::Disabled,
            subagent_slot: None,
            backends: None,
            agents_text: None,
            agent_paths: None,
            remote_workspace: false,
        });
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
