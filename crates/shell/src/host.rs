use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::extensions::ExtensionRuntime;
use crate::session::{
    self, bind_recorded_route, in_effect_endpoint, last_route, memory_from_parts,
    publish_in_effect, sampler_config_from_route, session_event_channel, thinking_for_snapshot,
    AgentEventCorrelation, AgentInboxDrainer, ChangesLedger, CompactPolicy, EventDeliveryPolicy,
    ExtensionOps, PermissionMode, RewindState, RouteMemoryState, RouteSnapshot, SessionEvent,
    SessionEventSender, SessionHandle, TurnCtx, INTERJECTION_NOTE, SUBAGENT_FOLLOWUP_NOTE,
};
use agent::{
    AgentCapabilities, PromptBundle, PromptCompiler, PromptEnvironment, PromptProfile, RoleCatalog,
    SystemPromptBase,
};
use chat::ChatStateHandle;
use mcp::{McpInteractionHandler, McpRuntime, McpRuntimeBinding, McpServerConfig};
use protocol::{ProviderScope, RouteItem, ThinkingLevel, WorkspaceIdentity};
use sampler::{SamplerConfig, SamplerHandle};
use skills::{DiscoveryRoots, DiscoverySource, SkillsConfig};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tools::{
    workspace_mutations, AgentControl, AgentPath, FileBackend, FileOpLock, NativeCommandBackend,
    NativeFileBackend, PermissionHandle, SessionPolicy, ToolBridge, ToolScope, WaitBounds,
    AGENT_COORDINATION_TOOLS,
};

#[cfg(any(test, feature = "test-support"))]
use crate::subagents::ChildSessionObserver;
use crate::subagents::{
    fork as subagent_fork, AgentControlSlot, AgentInboxDrainerSlot, AgentTreeManager,
    AgentTreeManagerConfig, CallerTaintSession, ChildConfigResolver, ChildSamplerFactory,
    ChildSessionConfig, ChildSessionFactory, SubagentBoot, SubagentOrigins,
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

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Default)]
struct SessionWiringTestSeams {
    prepared_subagent_boot: Arc<Mutex<Option<SubagentBoot>>>,
    fail_subagent_bind: bool,
    child_observer: Option<ChildSessionObserver>,
}

#[derive(Clone)]
pub struct PromptStartupWiring {
    pub interaction_mode: agent::InteractionMode,
    pub permission_mode: PermissionMode,
    pub prompt_base: SystemPromptBase,
    pub include_agents_md: bool,
    pub restore_persisted_permission_mode: bool,
}

impl Default for PromptStartupWiring {
    fn default() -> Self {
        Self {
            interaction_mode: agent::InteractionMode::Interactive,
            permission_mode: PermissionMode::Default,
            prompt_base: SystemPromptBase::Builtin,
            include_agents_md: true,
            restore_persisted_permission_mode: true,
        }
    }
}

#[derive(Clone)]
pub struct RouteWiring {
    pub provider_scope: ProviderScope,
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
    sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    disabled_providers: Option<Arc<crate::session::DisabledProviderReader>>,
    sampler_override: Arc<Mutex<Option<SamplerHandle>>>,
}

impl RouteWiring {
    pub fn new(provider_scope: ProviderScope) -> Self {
        Self {
            provider_scope,
            routes: Vec::new(),
            default_thinking_level: ThinkingLevel::Medium,
            startup_route: None,
            live_route: None,
            active_route: None,
            persist_new_route: false,
            sampling_access: None,
            disabled_providers: None,
            sampler_override: Arc::new(Mutex::new(None)),
        }
    }
}

#[derive(Clone)]
pub struct WorkspaceWiring {
    pub policy: SessionPolicy,
    pub tool_scope: ToolScope,
    pub tools_config: tools::ToolsConfig,
    pub can_background_bash: bool,
    file_op_lock: Option<FileOpLock>,
    workspace: Option<WorkspaceIdentity>,
    authorized_workspace: Option<WorkspaceIdentity>,
    backends: Option<ToolBackends>,
    storage: Option<chat::SessionStorageLayout>,
    interaction: Option<Arc<dyn tools::interaction::InteractionHandle>>,
}

impl Default for WorkspaceWiring {
    fn default() -> Self {
        Self {
            policy: SessionPolicy::default(),
            tool_scope: ToolScope::All,
            tools_config: tools::ToolsConfig::default(),
            can_background_bash: true,
            file_op_lock: None,
            workspace: None,
            authorized_workspace: None,
            backends: None,
            storage: None,
            interaction: None,
        }
    }
}

#[derive(Clone)]
pub struct ExtensionWiring {
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub extension_ops: ExtensionOps,
    pub skills: SkillsConfig,
    pub skill_user_dir: Option<PathBuf>,
    pub skill_home: Option<PathBuf>,
    pub skill_config_dir: Option<PathBuf>,
    mcp_bindings: Vec<McpRuntimeBinding>,
    mcp_interaction: Option<Arc<dyn McpInteractionHandler>>,
}

impl Default for ExtensionWiring {
    fn default() -> Self {
        Self {
            mcp_servers: BTreeMap::new(),
            extension_ops: ExtensionOps::disabled(),
            skills: SkillsConfig::default(),
            skill_user_dir: None,
            skill_home: None,
            skill_config_dir: None,
            mcp_bindings: Vec::new(),
            mcp_interaction: None,
        }
    }
}

#[derive(Clone)]
pub struct SubagentWiring {
    /// Root sessions start enabled. Child sessions do not use this wiring.
    pub subagents_enabled: bool,
    pub max_resident_subagents: usize,
    pub wait_bounds: WaitBounds,
    pub role_catalog: RoleCatalog,
    child_config_resolver: Option<Arc<dyn ChildConfigResolver>>,
    subagent_origins: SubagentOrigins,
    child_sampler_factory: Option<ChildSamplerFactory>,
    child_turn_admission: Option<crate::session::ChildTurnAdmission>,
    inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
}

impl Default for SubagentWiring {
    fn default() -> Self {
        Self {
            subagents_enabled: true,
            max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
            wait_bounds: WaitBounds::default(),
            role_catalog: RoleCatalog::builtin(),
            child_config_resolver: None,
            subagent_origins: SubagentOrigins::default(),
            child_sampler_factory: None,
            child_turn_admission: None,
            inbox_drainer: None,
        }
    }
}

#[derive(Clone)]
pub struct RuntimeWiring {
    pub task_log_limit_bytes: Option<u64>,
    pub session_log_limit_bytes: Option<u64>,
    pub background_task_auto_wake: bool,
    small_model: crate::aux_model::SmallModelRoute,
    aux_sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    aux_llm_client: Option<Arc<dyn crate::aux_model::AuxLlmClient>>,
    delivery_policy: EventDeliveryPolicy,
    resident_budget: Option<Arc<protocol::ContentBudget>>,
}

impl Default for RuntimeWiring {
    fn default() -> Self {
        Self {
            task_log_limit_bytes: None,
            session_log_limit_bytes: None,
            background_task_auto_wake: true,
            small_model: crate::aux_model::SmallModelRoute::Unconfigured,
            aux_sampling_access: None,
            aux_llm_client: None,
            delivery_policy: EventDeliveryPolicy::Native,
            resident_budget: None,
        }
    }
}

#[derive(Clone)]
pub struct SessionWiring {
    prompt: PromptStartupWiring,
    routing: RouteWiring,
    workspace_config: WorkspaceWiring,
    extensions: ExtensionWiring,
    subagents: SubagentWiring,
    runtime: RuntimeWiring,
    #[cfg(any(test, feature = "test-support"))]
    test_seams: SessionWiringTestSeams,
}

impl SessionWiring {
    pub fn prompt(&self) -> &PromptStartupWiring {
        &self.prompt
    }

    pub fn prompt_mut(&mut self) -> &mut PromptStartupWiring {
        &mut self.prompt
    }

    pub fn routing(&self) -> &RouteWiring {
        &self.routing
    }

    pub fn routing_mut(&mut self) -> &mut RouteWiring {
        &mut self.routing
    }

    pub fn workspace_config(&self) -> &WorkspaceWiring {
        &self.workspace_config
    }

    pub fn workspace_config_mut(&mut self) -> &mut WorkspaceWiring {
        &mut self.workspace_config
    }

    pub fn extensions(&self) -> &ExtensionWiring {
        &self.extensions
    }

    pub fn extensions_mut(&mut self) -> &mut ExtensionWiring {
        &mut self.extensions
    }

    pub fn subagents(&self) -> &SubagentWiring {
        &self.subagents
    }

    pub fn subagents_mut(&mut self) -> &mut SubagentWiring {
        &mut self.subagents
    }

    pub fn runtime(&self) -> &RuntimeWiring {
        &self.runtime
    }

    pub fn runtime_mut(&mut self) -> &mut RuntimeWiring {
        &mut self.runtime
    }

    pub fn with_resident_budget(mut self, budget: Arc<protocol::ContentBudget>) -> Self {
        self.runtime.resident_budget = Some(budget);
        self
    }

    pub fn tool_scope(&self) -> &ToolScope {
        &self.workspace_config.tool_scope
    }

    pub fn with_interaction_mode(mut self, mode: agent::InteractionMode) -> Self {
        self.prompt.interaction_mode = mode;
        self
    }

    pub fn with_permission_mode(mut self, mode: PermissionMode) -> Self {
        self.prompt.permission_mode = mode;
        self
    }

    /// Select the base template for the root session prompt.
    pub fn with_prompt_base(mut self, base: SystemPromptBase) -> Self {
        self.prompt.prompt_base = base;
        self
    }

    /// Control whether workspace rules are injected into the system prompt.
    pub fn with_agents_md(mut self, include: bool) -> Self {
        self.prompt.include_agents_md = include;
        self
    }

    /// Return the prompt configuration for this session startup.
    pub fn prompt_profile(&self) -> PromptProfile {
        PromptProfile {
            base: self.prompt.prompt_base.clone(),
            interaction_mode: self.prompt.interaction_mode,
            include_agents_md: self.prompt.include_agents_md,
        }
    }

    pub fn new(provider_scope: ProviderScope) -> Self {
        Self {
            prompt: PromptStartupWiring::default(),
            routing: RouteWiring::new(provider_scope),
            workspace_config: WorkspaceWiring::default(),
            extensions: ExtensionWiring::default(),
            subagents: SubagentWiring::default(),
            runtime: RuntimeWiring::default(),
            #[cfg(any(test, feature = "test-support"))]
            test_seams: SessionWiringTestSeams::default(),
        }
    }

    pub fn with_restore_persisted_permission_mode(mut self, restore: bool) -> Self {
        self.prompt.restore_persisted_permission_mode = restore;
        self
    }

    pub fn with_sampling_access(mut self, access: Arc<dyn sampler::SamplingAccess>) -> Self {
        self.routing.sampling_access = Some(access);
        self
    }

    pub fn with_aux_sampling_access(mut self, access: Arc<dyn sampler::SamplingAccess>) -> Self {
        self.runtime.aux_sampling_access = Some(access);
        self
    }

    pub fn with_small_model(mut self, small_model: crate::aux_model::SmallModelRoute) -> Self {
        self.runtime.small_model = small_model;
        self
    }

    pub fn small_model(&self) -> &crate::aux_model::SmallModelRoute {
        &self.runtime.small_model
    }

    pub fn with_aux_llm_client(mut self, client: Arc<dyn crate::aux_model::AuxLlmClient>) -> Self {
        self.runtime.aux_llm_client = Some(client);
        self
    }

    pub fn with_disabled_providers<F>(mut self, providers: F) -> Self
    where
        F: Fn(&mut dyn FnMut(&std::collections::BTreeSet<String>)) + Send + Sync + 'static,
    {
        self.routing.disabled_providers = Some(Arc::new(providers));
        self
    }

    pub fn with_mcp_interaction(mut self, interaction: Arc<dyn McpInteractionHandler>) -> Self {
        self.extensions.mcp_interaction = Some(interaction);
        self
    }

    pub fn with_interaction(
        mut self,
        interaction: Arc<dyn tools::interaction::InteractionHandle>,
    ) -> Self {
        self.workspace_config.interaction = Some(interaction);
        self
    }

    pub fn with_backends(mut self, workspace: WorkspaceIdentity, backends: ToolBackends) -> Self {
        self.workspace_config.authorized_workspace = Some(workspace.clone());
        self.workspace_config.workspace = Some(workspace);
        self.workspace_config.backends = Some(backends);
        self
    }

    pub fn with_storage(mut self, layout: chat::SessionStorageLayout) -> Self {
        self.workspace_config.storage = Some(layout);
        self
    }

    pub fn backends(&self) -> Option<&ToolBackends> {
        self.workspace_config.backends.as_ref()
    }

    pub fn with_tools_config(mut self, tools_config: tools::ToolsConfig) -> Self {
        self.workspace_config.tools_config = tools_config;
        self
    }

    pub fn workspace(&self) -> Option<&WorkspaceIdentity> {
        self.workspace_config.workspace.as_ref()
    }

    pub fn with_delivery_policy(mut self, policy: EventDeliveryPolicy) -> Self {
        self.runtime.delivery_policy = policy;
        self
    }

    pub fn with_max_resident_subagents(mut self, max_resident: usize) -> Self {
        self.subagents.max_resident_subagents = max_resident;
        self
    }

    pub fn with_wait_bounds(mut self, bounds: WaitBounds) -> Self {
        self.subagents.wait_bounds = bounds;
        self
    }

    pub fn with_role_catalog(mut self, catalog: RoleCatalog) -> Self {
        self.subagents.role_catalog = catalog;
        self
    }

    pub fn with_tool_scope(mut self, scope: ToolScope) -> Self {
        self.workspace_config.tool_scope = scope;
        self
    }

    pub fn with_can_background_bash(mut self, enabled: bool) -> Self {
        self.workspace_config.can_background_bash = enabled;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_prepared_subagent_boot(self, boot: SubagentBoot) -> Self {
        *self
            .test_seams
            .prepared_subagent_boot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(boot);
        self
    }

    pub fn with_inbox_drainer(mut self, drainer: Arc<dyn AgentInboxDrainer>) -> Self {
        self.subagents.inbox_drainer = Some(drainer);
        self
    }

    pub fn with_child_config_resolver(mut self, resolver: Arc<dyn ChildConfigResolver>) -> Self {
        self.subagents.child_config_resolver = Some(resolver);
        self
    }

    pub fn with_background_task_auto_wake(mut self, enabled: bool) -> Self {
        self.runtime.background_task_auto_wake = enabled;
        self
    }

    pub fn with_task_log_limits(
        mut self,
        task_limit_bytes: Option<u64>,
        session_limit_bytes: Option<u64>,
    ) -> Self {
        self.runtime.task_log_limit_bytes = task_limit_bytes;
        self.runtime.session_log_limit_bytes = session_limit_bytes;
        self
    }

    pub fn child_config_resolver(&self) -> Option<Arc<dyn ChildConfigResolver>> {
        self.subagents.child_config_resolver.clone()
    }

    pub fn with_subagent_origins(mut self, origins: SubagentOrigins) -> Self {
        self.subagents.subagent_origins = origins;
        self
    }

    pub fn subagent_origins(&self) -> &SubagentOrigins {
        &self.subagents.subagent_origins
    }

    /// Force `bind_subagent_manager` to fail. The session must not start.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_fail_subagent_bind(mut self) -> Self {
        self.test_seams.fail_subagent_bind = true;
        self
    }

    pub fn with_child_turn_admission<F>(mut self, check: F) -> Self
    where
        F: Fn(&ProviderScope) -> Result<(), String> + Send + Sync + 'static,
    {
        self.subagents.child_turn_admission = Some(Arc::new(check));
        self
    }

    pub fn with_child_sampler_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync + 'static,
    {
        self.subagents.child_sampler_factory = Some(Arc::new(factory));
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_child_observer<F>(mut self, observer: F) -> Self
    where
        F: Fn(&SessionHandle) + Send + Sync + 'static,
    {
        self.test_seams.child_observer = Some(Arc::new(observer));
        self
    }

    pub fn with_sampler_override(self, sampler: SamplerHandle) -> Self {
        *self
            .routing
            .sampler_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sampler);
        self
    }

    pub fn with_subagents(mut self, enabled: bool) -> Self {
        self.subagents.subagents_enabled = enabled;
        self
    }

    pub fn with_file_op_lock(mut self, lock: FileOpLock) -> Self {
        self.workspace_config.file_op_lock = Some(lock);
        self
    }

    pub fn with_route_catalog(
        mut self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
    ) -> Self {
        self.routing.routes = routes;
        self.routing.default_thinking_level = default_thinking_level;
        self
    }

    pub fn with_route_slots(
        mut self,
        startup: RouteSnapshot,
        live: Arc<Mutex<RouteSnapshot>>,
    ) -> Self {
        self.routing.startup_route = Some(startup);
        self.routing.live_route = Some(live);
        self
    }

    pub fn with_active_route(mut self, route: RouteSnapshot) -> Self {
        self.routing.active_route = Some(route);
        self
    }

    pub fn with_persisted_routes(mut self, persist: bool) -> Self {
        self.routing.persist_new_route = persist;
        self
    }

    pub fn with_policy(mut self, policy: SessionPolicy) -> Self {
        self.workspace_config.policy = policy;
        self
    }

    /// Session-scoped transports supplied by the host (for example MCP over ACP).
    pub fn with_mcp_bindings(mut self, bindings: Vec<McpRuntimeBinding>) -> Self {
        self.extensions.mcp_bindings = bindings;
        self
    }

    pub fn with_mcp_servers(mut self, mcp_servers: BTreeMap<String, McpServerConfig>) -> Self {
        self.extensions.mcp_servers = mcp_servers;
        self
    }

    pub fn with_extension_ops(mut self, extension_ops: ExtensionOps) -> Self {
        self.extensions.extension_ops = extension_ops;
        self
    }

    pub fn with_skills(mut self, skills: SkillsConfig) -> Self {
        self.extensions.skills = skills;
        self
    }

    pub fn with_skill_roots(
        mut self,
        skill_user_dir: Option<PathBuf>,
        skill_home: Option<PathBuf>,
        skill_config_dir: Option<PathBuf>,
    ) -> Self {
        self.extensions.skill_user_dir = skill_user_dir;
        self.extensions.skill_home = skill_home;
        self.extensions.skill_config_dir = skill_config_dir;
        self
    }
}

pub struct AgentHost;

struct BuiltTools {
    profile: PromptProfile,
    bundle: PromptBundle,
    bridge: Arc<ToolBridge>,
    base_capabilities: AgentCapabilities,
    workspace_git_root: Option<PathBuf>,
}

fn extract_explicit_custom_roles(catalog: &RoleCatalog) -> Vec<agent::AgentRole> {
    catalog
        .roles()
        .into_iter()
        .filter(|role| !RoleCatalog::is_builtin_role(&role.name))
        .cloned()
        .collect()
}

struct SessionHandles {
    sampler: SamplerHandle,
    chat: ChatStateHandle,
    permission: Arc<dyn PermissionHandle>,
}

struct AgentBuildExtras {
    agents_text: Option<String>,
    agent_paths: Option<(Vec<PathBuf>, Option<PathBuf>, Vec<PathBuf>)>,
    remote_workspace: bool,
}

pub(crate) struct StartupAgentsInit<'a> {
    pub cwd: &'a Path,
    pub profile: &'a PromptProfile,
    pub user_dir: Option<&'a Path>,
    pub session_home: Option<&'a Path>,
    pub agents_text: Option<String>,
    pub agent_paths: Option<(Vec<PathBuf>, Option<PathBuf>, Vec<PathBuf>)>,
    pub workspace_git_root: Option<Option<PathBuf>>,
    pub remote_workspace: bool,
}

pub(crate) struct PreparedStartupAgents {
    pub effective_agents_text: Option<String>,
    pub git_root: Option<PathBuf>,
    pub is_git_repo: bool,
}

pub(crate) fn environment_shell_for_bridge(
    bridge: &ToolBridge,
    remote_workspace: bool,
) -> tools::BackendShell {
    if remote_workspace && bridge.commands().is_native() {
        tools::BackendShell::Unknown
    } else {
        bridge.commands().shell_capability()
    }
}

fn local_dir_chain_from_root(cwd: &Path, root: &Path) -> Vec<PathBuf> {
    if !cwd.starts_with(root) {
        return vec![cwd.to_path_buf()];
    }
    let mut dirs = Vec::new();
    let mut cur = cwd.to_path_buf();
    loop {
        let at_root = cur == root;
        dirs.push(cur.clone());
        if at_root {
            break;
        }
        match cur.parent() {
            Some(parent) => cur = parent.to_path_buf(),
            None => break,
        }
    }
    dirs.reverse();
    dirs
}

fn collect_local_startup_agents_for_chain(
    cwd: &Path,
    user_dir: Option<&Path>,
    session_home: Option<&Path>,
    chain: &[PathBuf],
) -> tools::FormattedStartupAgentsMd {
    let mut entries = Vec::new();
    let mut push_if_readable = |path: PathBuf| {
        if let Ok(content) = std::fs::read_to_string(&path) {
            entries.push((path, content));
        }
    };
    if let Some(dir) = user_dir {
        push_if_readable(dir.join(tools::AGENTS_MD_FILENAME));
    }
    for dir in chain {
        push_if_readable(dir.join(tools::AGENTS_MD_FILENAME));
    }
    tools::format_startup_agents_md(
        cwd,
        session_home,
        &entries,
        tools::DEFAULT_STARTUP_AGENTS_MD_MAX_BYTES,
    )
}

pub(crate) fn prepare_startup_agents_on_bridge(
    bridge: &ToolBridge,
    init: StartupAgentsInit<'_>,
) -> PreparedStartupAgents {
    bridge.set_agents_md_remote_paths(init.remote_workspace);

    let explicit_git_root = init.workspace_git_root;
    let resolve_non_scan_git_root =
        |agent_paths_root: Option<Option<PathBuf>>| match &explicit_git_root {
            Some(root) => root.clone(),
            None => match agent_paths_root {
                Some(git_root) => git_root,
                None if init.remote_workspace => None,
                None => tools::git_root(init.cwd),
            },
        };

    let (effective_agents_text, resolved_git_root) = if !init.profile.include_agents_md {
        let git_root = resolve_non_scan_git_root(init.agent_paths.map(|(_, root, _)| root));
        (None, git_root)
    } else if let Some((paths, git_root, chain)) = init.agent_paths {
        let seed_git_root = resolve_non_scan_git_root(Some(git_root));
        bridge.seed_agents_md(paths, seed_git_root.clone(), chain, None);
        (Some(init.agents_text.unwrap_or_default()), seed_git_root)
    } else if let Some(text) = init.agents_text {
        (Some(text), resolve_non_scan_git_root(None))
    } else if init.remote_workspace {
        (Some(String::new()), resolve_non_scan_git_root(None))
    } else {
        let (formatted, git_root, chain) = match explicit_git_root {
            Some(None) => {
                let chain = vec![init.cwd.to_path_buf()];
                let formatted = collect_local_startup_agents_for_chain(
                    init.cwd,
                    init.user_dir,
                    init.session_home,
                    &chain,
                );
                (formatted, None, chain)
            }
            Some(Some(explicit_root)) => {
                let chain = local_dir_chain_from_root(init.cwd, &explicit_root);
                let formatted = collect_local_startup_agents_for_chain(
                    init.cwd,
                    init.user_dir,
                    init.session_home,
                    &chain,
                );
                (formatted, Some(explicit_root), chain)
            }
            None => {
                let formatted = agent::collect_startup_agents_md_with_roots(
                    init.cwd,
                    init.user_dir,
                    init.session_home,
                );
                let (git_root, chain) = tools::startup_dir_chain(init.cwd);
                (formatted, git_root, chain)
            }
        };
        let mut initial_paths = formatted.inlined_paths;
        initial_paths.extend(formatted.overflow_paths);
        let gitignore = git_root.as_deref().and_then(tools::build_gitignore);
        bridge.seed_agents_md(initial_paths, git_root.clone(), chain, gitignore);
        (Some(formatted.rendered), git_root)
    };

    let is_git_repo = resolved_git_root.is_some();
    PreparedStartupAgents {
        effective_agents_text,
        git_root: resolved_git_root,
        is_git_repo,
    }
}

pub(crate) fn compile_prompt_with_prepared_bridge(
    cwd: &Path,
    profile: &PromptProfile,
    bridge: &ToolBridge,
    caps: AgentCapabilities,
    effective_agents_text: Option<String>,
    is_git_repo: bool,
    remote_workspace: bool,
) -> PromptBundle {
    let env_shell = environment_shell_for_bridge(bridge, remote_workspace);
    let now = chrono::Local::now().date_naive();
    let mut compiler = PromptCompiler::new(
        profile,
        PromptEnvironment {
            cwd,
            date: now,
            shell: &env_shell,
            remote_workspace,
            is_git_repo,
        },
    )
    .with_tools(bridge)
    .with_capabilities(caps);
    if let Some(text) = effective_agents_text {
        compiler = compiler.with_agents_text(text);
    }
    compiler.compile()
}

fn build_prompt_and_bridge(
    cwd: PathBuf,
    profile: PromptProfile,
    wiring: &SessionWiring,
    agent_slot: Option<Arc<AgentControlSlot>>,
    extras: Option<AgentBuildExtras>,
) -> BuiltTools {
    let base_scope = if profile.interaction_mode == agent::InteractionMode::Headless {
        wiring.workspace_config.tool_scope.without_tool("ask_user")
    } else {
        wiring.workspace_config.tool_scope.clone()
    };
    let effective_can_bg = wiring.workspace_config.can_background_bash && base_scope.allows("bash");
    let narrowed_scope = subagent_fork::tighten_scope_for_max_resident(
        subagent_fork::tighten_scope_for_background_bash(base_scope, effective_can_bg),
        wiring.subagents.max_resident_subagents,
    );
    let effective_scope = subagent_fork::complete_allowset_deferred_bridge(
        narrowed_scope,
        &ToolScope::All,
        &BTreeSet::new(),
        &wiring.workspace_config.tools_config,
        None,
    );
    let backends = wiring.workspace_config.backends.as_ref();
    let mut bridge = if let Some(backends) = backends {
        let commands = Arc::clone(&backends.commands);
        let files = Arc::clone(&backends.files);
        let lock = wiring
            .workspace_config
            .file_op_lock
            .clone()
            .unwrap_or_else(|| workspace_mutations().lock_for(&files.authority()));
        ToolBridge::mvp_with(Some(files), commands, lock)
    } else {
        let mut bridge = ToolBridge::mvp();
        if let Some(lock) = wiring.workspace_config.file_op_lock.clone() {
            bridge = bridge.with_file_op_lock(lock);
        }
        bridge
    }
    .with_can_background_bash(effective_can_bg)
    .with_tool_scope(effective_scope.clone())
    .with_tools_config(wiring.workspace_config.tools_config.clone());
    if let Some(interaction) = wiring.workspace_config.interaction.clone() {
        bridge.set_interaction(interaction);
    }
    if let Some(slot) = agent_slot {
        if AGENT_COORDINATION_TOOLS
            .iter()
            .any(|name| effective_scope.allows(name))
        {
            bridge.register_agents(slot as Arc<dyn AgentControl>, wiring.subagents.wait_bounds);
        }
    }
    let bridge = Arc::new(bridge);
    let (remote_workspace, agents_text, agent_paths) = match extras {
        Some(extra) => (extra.remote_workspace, extra.agents_text, extra.agent_paths),
        None => (false, None, None),
    };
    let prepared_agents = prepare_startup_agents_on_bridge(
        bridge.as_ref(),
        StartupAgentsInit {
            cwd: &cwd,
            profile: &profile,
            user_dir: wiring.extensions.skill_user_dir.as_deref(),
            session_home: wiring.extensions.skill_home.as_deref(),
            agents_text,
            agent_paths,
            workspace_git_root: None,
            remote_workspace,
        },
    );
    let dropped_without_bridge = bridge.dropped_without_bridge();
    if !dropped_without_bridge.is_empty() {
        tracing::warn!(
            tools = ?dropped_without_bridge,
            "dropped over-budget tools because tool_search/tool_call bridge is unavailable"
        );
    }
    let registered_tools: BTreeSet<String> = bridge.callable_tool_names();
    let deferred_tools: BTreeSet<String> = bridge.hidden_deferred_names();
    let can_spawn =
        registered_tools.contains("spawn_agent") && wiring.subagents.max_resident_subagents > 0;
    let fallback_route = wiring
        .routing
        .active_route
        .as_ref()
        .or(wiring.routing.startup_route.as_ref())
        .or_else(|| wiring.routing.routes.first());
    let available_models = if can_spawn {
        match fallback_route {
            Some(route) => subagent_fork::available_model_options(&wiring.routing.routes, route),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let available_roles = if can_spawn {
        wiring
            .subagents
            .role_catalog
            .roles()
            .into_iter()
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let caps = AgentCapabilities {
        self_path: AgentPath::ROOT_STR.to_string(),
        role_name: "default".to_string(),
        role_instructions: String::new(),
        can_background_bash: effective_can_bg && registered_tools.contains("bash"),
        max_resident_subagents: wiring.subagents.max_resident_subagents,
        wait_bounds: wiring.subagents.wait_bounds,
        available_roles,
        available_models,
        registered_tools,
        deferred_tools,
        ..Default::default()
    };
    let base_capabilities = caps.clone();
    let bundle = compile_prompt_with_prepared_bridge(
        &cwd,
        &profile,
        bridge.as_ref(),
        caps,
        prepared_agents.effective_agents_text,
        prepared_agents.is_git_repo,
        remote_workspace,
    );
    BuiltTools {
        profile,
        bundle,
        bridge,
        base_capabilities,
        workspace_git_root: prepared_agents.git_root,
    }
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

fn expand_skill_path(raw: &str, home: Option<&Path>, base: &Path) -> Option<PathBuf> {
    if raw == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(base.join(path))
    }
}

fn collect_protected_skill_roots(roots: &DiscoveryRoots, config: &SkillsConfig) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !out.contains(&path) {
            out.push(path);
        }
    };
    if let Some(home) = &roots.home {
        push_unique(home.join(".agents").join("skills"));
        push_unique(home.join(".agents").join("agents"));
    }
    if let Some(user_dir) = &roots.user_dir {
        push_unique(user_dir.join("agents"));
    }
    let base = roots
        .config_dir
        .as_deref()
        .or(roots.user_dir.as_deref())
        .unwrap_or(roots.cwd.as_path());
    for raw in &config.paths {
        if let Some(path) = expand_skill_path(raw, roots.home.as_deref(), base) {
            push_unique(path);
        }
    }
    out
}

fn build_aux_model_router(
    small_model: crate::aux_model::SmallModelRoute,
    live_slot: Arc<Mutex<RouteSnapshot>>,
    sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    content_budget: Option<Arc<protocol::ContentBudget>>,
    disabled_providers: Option<Arc<crate::session::DisabledProviderReader>>,
    client_override: Option<Arc<dyn crate::aux_model::AuxLlmClient>>,
) -> Arc<crate::aux_model::AuxModelRouter> {
    let slot_reader = Arc::clone(&live_slot);
    let main_route: crate::aux_model::MainRouteReader = Arc::new(move || {
        slot_reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    });
    let client: Arc<dyn crate::aux_model::AuxLlmClient> = client_override.unwrap_or_else(|| {
        Arc::new(crate::aux_model::SamplerAuxClient::new(
            sampling_access.clone(),
            content_budget.clone(),
        ))
    });
    let mut router = crate::aux_model::AuxModelRouter::new(
        small_model,
        main_route,
        sampling_access,
        content_budget,
        client,
    )
    .with_live_slot(live_slot);
    if let Some(disabled) = disabled_providers {
        router = router.with_disabled_providers(disabled);
    }
    Arc::new(router)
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
    explicit_config_roles: Vec<agent::AgentRole>,
) -> crate::session::PreparedSession {
    match wiring.prompt.permission_mode {
        PermissionMode::Bypass => permission.set_bypass(true),
        PermissionMode::Auto => permission.set_auto_approve(true),
        PermissionMode::AcceptEdits => permission.set_accept_edits(true),
        PermissionMode::Default => {}
    }
    let sampler_events = Arc::new(tokio::sync::Mutex::new(sampler.subscribe()));
    let executor_session_id = session_stem(&chat.path());
    let (event_tx, event_rx) = session_event_channel();
    if let Some(budget) = wiring.runtime.delivery_policy.budget() {
        sampler.set_content_budget(Some(Arc::clone(budget)));
        event_tx.bind_identity(&executor_session_id, &executor_session_id, &chat.path(), 0);
    }
    if let EventDeliveryPolicy::ReliablePrepared(_, admission) = &wiring.runtime.delivery_policy {
        let _ = admission.set_presentation_root(&chat.path(), &executor_session_id);
    }
    let event_tx = event_tx.with_policy(wiring.runtime.delivery_policy.clone());
    for text in boot.notices {
        let _ = event_tx.send(SessionEvent::Notice { text });
    }
    let rewind = Arc::new(
        RewindState::new(chat.path())
            .with_writable_roots(wiring.workspace_config.policy.writable_roots.clone()),
    );
    let is_remote = wiring.workspace_config.workspace.as_ref().map_or_else(
        || wiring.workspace_config.policy.policy.uses_remote_paths(),
        |workspace| !matches!(workspace.namespace(), "native" | "local"),
    );
    let repo_root = if is_remote {
        None
    } else {
        tools::git_root(&cwd)
    };
    let subagents_enabled = wiring.subagents.subagents_enabled;
    let mcp_servers = wiring.extensions.mcp_servers.clone();
    let (extensions, tandrio_home, protected_skill_roots) = {
        let explicit_discovery =
            wiring
                .workspace_config
                .backends
                .as_ref()
                .is_some_and(|backends| {
                    crate::discovery_backend::uses_explicit_discovery(
                        backends.discovery_files.as_ref(),
                    )
                });
        let mut runtime = if explicit_discovery {
            ExtensionRuntime::without_skill_scan(
                wiring.extensions.mcp_servers,
                cwd.clone(),
                wiring.extensions.skills,
                wiring.extensions.skill_user_dir,
                wiring.extensions.skill_home,
                wiring.extensions.skill_config_dir,
            )
        } else {
            ExtensionRuntime::new(
                wiring.extensions.mcp_servers,
                cwd.clone(),
                wiring.extensions.skills,
                wiring.extensions.skill_user_dir,
                wiring.extensions.skill_home,
                wiring.extensions.skill_config_dir,
            )
        };
        if runtime.mcp.is_some() || !wiring.extensions.mcp_bindings.is_empty() {
            let injected_names: std::collections::HashSet<_> = wiring
                .extensions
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
            bindings.extend(wiring.extensions.mcp_bindings);
            runtime.mcp = Some(Arc::new(McpRuntime::from_bindings(
                executor_session_id.clone(),
                bindings,
                cwd.clone(),
            )));
        }
        if let Some(handler) = wiring.extensions.mcp_interaction.clone() {
            if let Some(mcp) = &runtime.mcp {
                mcp.set_interaction(handler);
            }
        }
        let ops = match runtime.mcp {
            Some(mcp) => ExtensionOps::from_runtime(mcp),
            None => wiring.extensions.extension_ops,
        };
        let tandrio_home = runtime.discovery_roots.user_dir.clone();
        let protected_skill_roots =
            collect_protected_skill_roots(&runtime.discovery_roots, &runtime.skills_config);
        ops.configure_skills(
            runtime.skills_config,
            runtime.discovery_roots,
            Arc::clone(&runtime.skills),
        );
        if !explicit_discovery {
            ops.publish_skills(&built.bridge);
        }
        (ops, tandrio_home, protected_skill_roots)
    };
    let log_config = tools::TaskLogConfig {
        task_limit_bytes: wiring
            .runtime
            .task_log_limit_bytes
            .unwrap_or(tools::DEFAULT_TASK_LIMIT_BYTES),
        session_limit_bytes: wiring
            .runtime
            .session_log_limit_bytes
            .unwrap_or(tools::DEFAULT_SESSION_LIMIT_BYTES),
        writer_queue_capacity: tools::DEFAULT_WRITER_QUEUE_CAPACITY,
    };
    let store = open_task_log_store(&chat, log_config, &event_tx);
    built.bridge.tasks.set_log_store(store);
    built
        .bridge
        .bind_owner_session_id(executor_session_id.clone());

    let live_root_policy = Some(Arc::new(std::sync::RwLock::new(
        wiring.workspace_config.policy.clone(),
    )));
    let caller_taint = Some(Arc::new(CallerTaintSession::new_root(
        executor_session_id.clone(),
    )));
    let root_wait_bounds = wiring.subagents.wait_bounds;
    let root_max_resident = wiring.subagents.max_resident_subagents;
    let aux_live_slot = match &boot.live_route {
        Some(live) => Arc::new(Mutex::new(
            live.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        )),
        None => {
            let endpoint = in_effect_endpoint(&sampler, boot.state.accepts_images);
            let placeholder = RouteSnapshot {
                route_name: boot.state.route_name.clone(),
                model_id: boot.state.provider_scope.model.clone(),
                parallel_tool_calls: endpoint.parallel_tool_calls,
                endpoint: endpoint.clone(),
                reasoning: boot.state.reasoning,
                startup_thinking: boot.state.thinking,
                thinking_map: boot.state.thinking_map.clone(),
            };
            let slot = Arc::new(Mutex::new(placeholder));
            let slot_opt = Some(Arc::clone(&slot));
            publish_in_effect(
                &slot_opt,
                &boot.routes,
                boot.startup_route.as_ref(),
                &boot.state,
                endpoint,
            );
            slot
        }
    };
    let aux_model = build_aux_model_router(
        wiring.runtime.small_model,
        aux_live_slot,
        wiring
            .runtime
            .aux_sampling_access
            .or(wiring.routing.sampling_access),
        event_tx.budget(),
        wiring.routing.disabled_providers.clone(),
        wiring.runtime.aux_llm_client,
    );
    let discovery_files = wiring
        .workspace_config
        .backends
        .as_ref()
        .filter(|backends| {
            crate::discovery_backend::uses_explicit_discovery(backends.discovery_files.as_ref())
        })
        .map(|backends| Arc::clone(&backends.discovery_files));
    let agents_md_enabled = built.profile.include_agents_md;
    let role_catalog = Arc::new(std::sync::RwLock::new(
        wiring.subagents.role_catalog.clone(),
    ));
    let remote_workspace = wiring
        .workspace_config
        .workspace
        .as_ref()
        .is_some_and(|ws| !matches!(ws.namespace(), "native" | "local"))
        || wiring.workspace_config.policy.policy.uses_remote_paths();
    let system_prompt_spec = Some(Arc::new(crate::session::SystemPromptRebuildSpec {
        profile: built.profile.clone(),
        base_capabilities: built.base_capabilities,
        remote_workspace,
        workspace_git_root: built.workspace_git_root,
        explicit_config_roles,
        last_agents_rendered: Arc::new(std::sync::Mutex::new(built.bundle.initial_agents_text)),
        freeze_inherited_prompt: false,
    }));
    let turn_ctx = TurnCtx {
        sampler,
        sampler_events,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat,
        bridge: built.bridge,
        permission,
        cwd,
        workspace: wiring.workspace_config.authorized_workspace.clone(),
        provider_scope: boot.state.provider_scope,
        policy: wiring.workspace_config.policy,
        events: event_tx,
        max_turns: boot.max_turns,
        rewind,
        compact: CompactPolicy::new(),
        extensions,
        cmd_tx: mpsc::unbounded_channel().0,
        #[cfg(any(test, feature = "test-support"))]
        test_hooks: crate::session::TurnTestHooks::default(),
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
        steer_note: INTERJECTION_NOTE,
        resume_queue_after_cancel: false,
        changes,
        executor_session_id: executor_session_id.clone(),
        change_turn: TurnCtx::idle_change_turn(),
        background_task_auto_wake: wiring.runtime.background_task_auto_wake,
        tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: wiring.subagents.inbox_drainer,
        current_turn_id: TurnCtx::idle_current_turn_id(),
        live_root_policy,
        caller_taint,
        event_correlation: Some(AgentEventCorrelation {
            root_session_id: executor_session_id.clone(),
            parent_session_id: None,
            session_id: executor_session_id,
            agent_path: "/root".to_string(),
            turn_id: None,
            tool_call_id: None,
        }),
        tandrio_home,
        protected_skill_roots,
        repo_root,
        auto_title_enabled: true,
        aux_model,
        effort_auto: TurnCtx::idle_effort_auto(),
        agents_md_enabled,
        discovery_files,
        role_catalog,
        system_prompt_spec,
        agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
        agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
        request_surfaces: TurnCtx::idle_request_surfaces(),
        inherited_fork_surface: None,
    };
    let origins = wiring.subagents.subagent_origins.clone();
    let mut prepared = session::prepare_session(
        built.profile,
        turn_ctx,
        event_rx,
        mcp_servers,
        None,
        subagents_enabled,
        origins,
    );
    prepared.set_subagent_tree_config(root_wait_bounds, root_max_resident);
    prepared.set_restore_persisted_permission_mode(wiring.prompt.restore_persisted_permission_mode);
    prepared
}

pub(crate) struct LoadedChildChat {
    chat: ChatStateHandle,
    pub(crate) bridge: Arc<ToolBridge>,
}

pub(crate) async fn prepare_child_discovery(
    config: &mut ChildSessionConfig,
    inherited: Option<&SessionInheritance>,
) -> Result<(), HostError> {
    let explicit_discovery = inherited.is_some_and(|inherited| {
        crate::discovery_backend::uses_explicit_discovery(
            inherited.backends.discovery_files.as_ref(),
        )
    });
    if explicit_discovery {
        let inherited = inherited.expect("explicit discovery");
        let workspace = inherited.authorized_workspace.as_ref().ok_or_else(|| {
            HostError::Resume("remote discovery requires an authorized workspace".into())
        })?;
        if !config.cwd.is_absolute()
            || !workspace
                .roots()
                .iter()
                .any(|root| protocol::workspace::normalize_lexically(&config.cwd).starts_with(root))
        {
            return Err(HostError::Resume(
                "child cwd is outside authorized workspace".into(),
            ));
        }
        config.discovery_roots.cwd = config.cwd.clone();
        config.discovery_roots.git_root = crate::discovery_backend::workspace_git_root(
            Arc::clone(&inherited.backends.discovery_files),
            workspace,
            &config.cwd,
            CancellationToken::new(),
        )
        .await;
        config.reload_spec.discovery_roots = config.discovery_roots.clone();
    }
    Ok(())
}

pub(crate) async fn build_child_bridge_overrides(
    config: &ChildSessionConfig,
    inherited: Option<&SessionInheritance>,
) -> Result<Option<subagent_fork::ChildBridgeOverrides>, HostError> {
    let Some(inherited) = inherited else {
        return Ok(None);
    };
    let remote_workspace = !matches!(inherited.workspace.namespace(), "native" | "local");
    let (agents_text, agent_paths) = if crate::discovery_backend::uses_explicit_discovery(
        inherited.backends.discovery_files.as_ref(),
    ) {
        let workspace = inherited.authorized_workspace.as_ref().ok_or_else(|| {
            HostError::Resume("remote discovery requires an authorized workspace".into())
        })?;
        if !config.cwd.is_absolute()
            || !workspace
                .roots()
                .iter()
                .any(|root| protocol::workspace::normalize_lexically(&config.cwd).starts_with(root))
        {
            return Err(HostError::Resume(
                "child cwd is outside authorized workspace".into(),
            ));
        }
        let remote = crate::discovery_backend::read_agents_markdown(
            Arc::clone(&inherited.backends.discovery_files),
            workspace,
            &config.discovery_roots,
            CancellationToken::new(),
        )
        .await;
        let mut initial_paths = remote.inlined_paths;
        initial_paths.extend(remote.overflow_paths);
        (
            Some(remote.rendered),
            Some((
                initial_paths,
                config.discovery_roots.git_root.clone(),
                remote.allowed_dirs,
            )),
        )
    } else {
        (None, None)
    };
    Ok(Some(subagent_fork::ChildBridgeOverrides {
        files: Some(Arc::clone(&inherited.backends.files)),
        commands: Some(Arc::clone(&inherited.backends.commands)),
        remote_workspace,
        agents_text,
        agent_paths,
        interaction: inherited.interaction.clone(),
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn load_child_chat(
    config: &mut ChildSessionConfig,
    session_path: PathBuf,
    file_op_lock: FileOpLock,
    reload: bool,
    agent_path: &str,
    role_catalog: &RoleCatalog,
    child_control_slot: Option<Arc<dyn AgentControl>>,
    inherited: Option<SessionInheritance>,
    precomputed_overrides: Option<Option<subagent_fork::ChildBridgeOverrides>>,
    fork_identities: chat::ForkToolHistory,
) -> Result<LoadedChildChat, HostError> {
    let overrides = match precomputed_overrides {
        Some(overrides) => overrides,
        None => build_child_bridge_overrides(config, inherited.as_ref()).await?,
    };
    let (bundle, bridge) = subagent_fork::build_child_tool_bridge_and_prompt_with(
        config,
        file_op_lock,
        agent_path,
        role_catalog,
        child_control_slot,
        overrides,
    );
    if reload {
        *bridge
            .file_read_initialization()
            .try_lock()
            .expect("unpublished bridge") = tools::FileReadInitialization::Pending;
    }
    let initial_items = config.initial_items.take();
    let chat = if reload {
        let (system_prompt, env_override) = match &config.fork_surface {
            Some(surface) => (surface.effective_system_prompt.clone(), None),
            None => (
                bundle.system_prompt.clone(),
                Some(bundle.environment_context.clone()),
            ),
        };
        ChatStateHandle::load_with_environment_budget(
            session_path,
            system_prompt,
            env_override,
            inherited.as_ref().and_then(|value| value.budget.clone()),
        )
        .await?
    } else if let Some(items) = initial_items {
        ChatStateHandle::spawn_forked_with_identities(session_path, items, fork_identities).await?
    } else {
        ChatStateHandle::spawn_with_environment_budget(
            session_path,
            bundle.system_prompt,
            Some(bundle.environment_context),
            inherited.as_ref().and_then(|value| value.budget.clone()),
        )
        .await?
    };
    Ok(LoadedChildChat { chat, bridge })
}

pub(crate) struct ChildSessionWiring {
    pub origins: SubagentOrigins,
    pub changes: Option<Arc<crate::ChangesLedger>>,
    pub inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
    pub live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    pub caller_taint: Option<Arc<CallerTaintSession>>,
    pub event_correlation: Option<AgentEventCorrelation>,
    pub task_log_limit_bytes: Option<u64>,
    pub session_log_limit_bytes: Option<u64>,
    pub delivery: EventDeliveryPolicy,
    pub inherited: Option<SessionInheritance>,
    pub tandrio_home: Option<PathBuf>,
    pub protected_skill_roots: Vec<PathBuf>,
    pub sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    pub aux_sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    pub disabled_providers: Option<Arc<crate::session::DisabledProviderReader>>,
    pub small_model: crate::aux_model::SmallModelRoute,
    pub aux_llm_client: Option<Arc<dyn crate::aux_model::AuxLlmClient>>,
    pub role_catalog: Arc<std::sync::RwLock<RoleCatalog>>,
}

pub(crate) fn finish_child_session(
    config: ChildSessionConfig,
    loaded: LoadedChildChat,
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    provider_scope: ProviderScope,
    child_wiring: ChildSessionWiring,
) -> SessionHandle {
    let subagents_enabled = AGENT_COORDINATION_TOOLS
        .iter()
        .any(|name| config.effective_tool_scope.allows(name));
    finish_child_session_inner(
        config,
        loaded,
        sampler,
        permission,
        provider_scope,
        child_wiring,
        subagents_enabled,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_child_session_inner(
    mut config: ChildSessionConfig,
    loaded: LoadedChildChat,
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    provider_scope: ProviderScope,
    child_wiring: ChildSessionWiring,
    subagents_enabled: bool,
) -> SessionHandle {
    let delivery = child_wiring.delivery;
    let inherited = child_wiring.inherited;
    let LoadedChildChat { chat, bridge } = loaded;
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
    let log_config = tools::TaskLogConfig {
        task_limit_bytes: child_wiring
            .task_log_limit_bytes
            .unwrap_or(tools::DEFAULT_TASK_LIMIT_BYTES),
        session_limit_bytes: child_wiring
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
    let is_remote = inherited.as_ref().map_or_else(
        || config.policy.policy.uses_remote_paths(),
        |item| !matches!(item.workspace.namespace(), "native" | "local"),
    );
    let tandrio_home = config
        .discovery_roots
        .user_dir
        .clone()
        .or(child_wiring.tandrio_home);
    let mut protected_skill_roots =
        collect_protected_skill_roots(&config.discovery_roots, &config.skills);
    for root in child_wiring.protected_skill_roots {
        if !protected_skill_roots.contains(&root) {
            protected_skill_roots.push(root);
        }
    }
    let repo_root = if is_remote {
        None
    } else {
        tools::git_root(&config.cwd)
    };

    let aux_model = build_aux_model_router(
        child_wiring.small_model,
        Arc::new(Mutex::new(config.route.clone())),
        child_wiring
            .aux_sampling_access
            .or(child_wiring.sampling_access),
        delivery.budget().cloned(),
        child_wiring.disabled_providers.clone(),
        child_wiring.aux_llm_client,
    );
    aux_model.sync_catalog_routes(&routes);
    let child_discovery_files = if explicit_discovery {
        inherited
            .as_ref()
            .map(|item| Arc::clone(&item.backends.discovery_files))
    } else {
        None
    };
    let child_agents_md_enabled = config.prompt_profile.include_agents_md;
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
        #[cfg(any(test, feature = "test-support"))]
        test_hooks: crate::session::TurnTestHooks::default(),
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
        steer_note: SUBAGENT_FOLLOWUP_NOTE,
        resume_queue_after_cancel: true,
        changes: child_wiring.changes,
        executor_session_id,
        change_turn: TurnCtx::idle_change_turn(),
        background_task_auto_wake: false,
        tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: child_wiring.inbox_drainer,
        current_turn_id: TurnCtx::idle_current_turn_id(),
        live_root_policy: child_wiring.live_root_policy,
        caller_taint: child_wiring.caller_taint,
        event_correlation: child_wiring.event_correlation,
        tandrio_home,
        protected_skill_roots,
        repo_root,
        auto_title_enabled: false,
        aux_model,
        effort_auto: TurnCtx::idle_effort_auto(),
        agents_md_enabled: child_agents_md_enabled,
        discovery_files: child_discovery_files,
        role_catalog: child_wiring.role_catalog,
        system_prompt_spec: None,
        agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
        agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
        request_surfaces: TurnCtx::idle_request_surfaces(),
        inherited_fork_surface: config.fork_surface.clone().map(Arc::new),
    };
    let mut prepared = session::prepare_session(
        config.prompt_profile,
        turn_ctx,
        event_rx,
        mcp_servers,
        Some(config.reload_spec),
        subagents_enabled,
        child_wiring.origins,
    );
    if let Some(inherited) = inherited {
        prepared.handle = prepared.handle.with_workspace(inherited.workspace);
        prepared.handle = prepared
            .handle
            .with_discovery_files(inherited.backends.discovery_files);
        if let Some(budget) = inherited.budget {
            prepared.handle = prepared.handle.with_budget(budget);
        }
        if let Some(source) = inherited.discovery {
            prepared
                .handle
                .extensions()
                .set_discovery_source(Some(source));
        }
    }
    if let Some(budget) = delivery.budget() {
        if prepared.handle.budget_addr().is_none() {
            prepared.handle = prepared.handle.with_budget(Arc::clone(budget));
        }
    }
    session::start_prepared(prepared)
}

struct SessionWorkspaceScopes {
    workspace: WorkspaceIdentity,
    authorized_workspace: WorkspaceIdentity,
}

impl AgentHost {
    pub async fn new_session(
        cwd: PathBuf,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
        wiring: SessionWiring,
    ) -> Result<SessionHandle, HostError> {
        let cwd = tokio::fs::canonicalize(cwd).await?;
        let authorized_workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![])
            .map_err(|err| HostError::Resume(err.to_string()))?;
        let workspace = WorkspaceIdentity::new(
            "native".into(),
            cwd,
            wiring.workspace_config.policy.writable_roots.clone(),
        )
        .map_err(|err| HostError::Resume(err.to_string()))?;
        Self::new_session_in_workspace_with_authorized_scope(
            SessionWorkspaceScopes {
                workspace,
                authorized_workspace,
            },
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
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
        max_turns: Option<u32>,
        wiring: SessionWiring,
    ) -> Result<SessionHandle, HostError> {
        let cwd = tokio::fs::canonicalize(cwd).await?;
        let authorized_workspace = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![])
            .map_err(|err| HostError::Resume(err.to_string()))?;
        let workspace = WorkspaceIdentity::new(
            "native".into(),
            cwd,
            wiring.workspace_config.policy.writable_roots.clone(),
        )
        .map_err(|err| HostError::Resume(err.to_string()))?;
        Self::new_session_in_workspace_with_authorized_scope(
            SessionWorkspaceScopes {
                workspace,
                authorized_workspace,
            },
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
        wiring.workspace_config.policy.policy = wiring
            .workspace_config
            .policy
            .policy
            .clone()
            .with_workspace_path_mode(remote_workspace);
        if wiring.workspace_config.backends.is_none() {
            if remote_workspace {
                return Err(HostError::Resume(
                    "remote workspace requires bound backends".into(),
                ));
            }
            wiring = install_native(&workspace, wiring);
        } else {
            wiring.workspace_config.workspace = Some(workspace.clone());
            if wiring.workspace_config.file_op_lock.is_none() {
                let authority = wiring
                    .workspace_config
                    .backends
                    .as_ref()
                    .map(|backends| backends.files.authority())
                    .unwrap_or_else(|| "native".into());
                wiring.workspace_config.file_op_lock =
                    Some(workspace_mutations().lock_for(&authority));
            }
        }
        wiring.workspace_config.authorized_workspace = Some(authorized_workspace);
        let cwd = workspace
            .roots()
            .first()
            .cloned()
            .ok_or_else(|| HostError::Resume("workspace has no root".into()))?;
        let auto_compact = sampler.auto_compact_threshold_percent;
        let sampler_config = match &wiring.routing.active_route {
            Some(active) => {
                sampler_config_from_route(active, auto_compact).map_err(HostError::Resume)?
            }
            None => sampler,
        };
        wiring.routing.provider_scope = sampler_config.provider_scope.clone();
        let assemble =
            wiring.subagents.subagents_enabled && wiring.subagents.child_config_resolver.is_some();
        let slot = assemble.then(AgentControlSlot::new);
        let root_drainer_slot = assemble.then(AgentInboxDrainerSlot::new);
        if let Some(ref drainer) = root_drainer_slot {
            if wiring.subagents.inbox_drainer.is_none() {
                wiring.subagents.inbox_drainer =
                    Some(Arc::clone(drainer) as Arc<dyn AgentInboxDrainer>);
            }
        }
        let explicit_config_roles = extract_explicit_custom_roles(&wiring.subagents.role_catalog);
        let agents = prepare_agents(&wiring, &workspace).await;
        let role_notices = prepare_roles(
            &mut wiring,
            &workspace,
            agents.as_ref().and_then(|(_, root)| root.as_deref()),
        )
        .await;
        let built = build_prompt_and_bridge(
            cwd.clone(),
            wiring.prompt_profile(),
            &wiring,
            slot.clone(),
            Some(AgentBuildExtras {
                agents_text: agents.as_ref().map(|(remote, _)| remote.rendered.clone()),
                agent_paths: agents.as_ref().map(|(remote, git_root)| {
                    let mut paths = remote.inlined_paths.clone();
                    paths.extend(remote.overflow_paths.clone());
                    (paths, git_root.clone(), remote.allowed_dirs.clone())
                }),
                remote_workspace,
            }),
        );
        let resuming = resume_path.is_some();
        let chat = match resume_path {
            Some(path) => ChatStateHandle::load_with_environment_budget(
                path,
                built.bundle.system_prompt.clone(),
                Some(built.bundle.environment_context.clone()),
                wiring.runtime.delivery_policy.budget().cloned(),
            )
            .await
            .map_err(|error| HostError::Resume(error.to_string()))?,
            None => {
                let path = if let Some(layout) = &wiring.workspace_config.storage {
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
                    built.bundle.system_prompt.clone(),
                    Some(built.bundle.environment_context.clone()),
                    wiring.runtime.delivery_policy.budget().cloned(),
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
                if let Some(active) = &wiring.routing.active_route {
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
                &wiring.routing.routes,
                wiring.routing.startup_route.as_ref(),
                recorded.as_ref(),
                wiring.routing.default_thinking_level,
                boot.state.clone(),
            );
            boot.state = bind.state;
            boot.sampling_blocked = bind.sampling_blocked;
            boot.notices = bind.notices;
            if !bind.sampling_blocked {
                publish_in_effect(
                    &wiring.routing.live_route,
                    &wiring.routing.routes,
                    wiring.routing.startup_route.as_ref(),
                    &boot.state,
                    in_effect_endpoint(&sampler, boot.state.accepts_images),
                );
            }
        }
        boot.notices.extend(role_notices);
        let loaded = if assemble {
            let resolver = wiring
                .subagents
                .child_config_resolver
                .clone()
                .ok_or_else(|| HostError::Resume("child config resolver missing".into()))?;
            let boot = match take_prepared_boot(&wiring) {
                Some(prepared_boot) => prepared_boot,
                None => SubagentBoot::load(chat.path(), resolver.as_ref())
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
        if resuming {
            *built
                .bridge
                .file_read_initialization()
                .try_lock()
                .expect("unpublished bridge") = tools::FileReadInitialization::Pending;
        }
        let mut prepared = finish_session(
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
            explicit_config_roles,
        );
        prepared.handle = prepared.handle.with_workspace(workspace.clone());
        if let Some(backends) = wiring.workspace_config.backends.clone() {
            prepared.handle = prepared
                .handle
                .with_discovery_files(Arc::clone(&backends.discovery_files));
            if crate::discovery_backend::uses_explicit_discovery(backends.discovery_files.as_ref())
            {
                let mut roots = crate::discovery_backend::filter_remote_discovery_roots(
                    prepared.handle.extensions().discovery_roots(),
                    &workspace,
                );
                roots.git_root = agents.as_ref().and_then(|(_, root)| root.clone());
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
        if let Some(budget) = wiring.runtime.delivery_policy.budget() {
            prepared.handle = prepared.handle.with_budget(Arc::clone(budget));
        }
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
        install_disabled_providers(&prepared.handle, &wiring);
        Ok(session::start_prepared(prepared))
    }

    pub fn new_session_with_handles(
        cwd: PathBuf,
        sampler: SamplerHandle,
        chat: ChatStateHandle,
        permission: Arc<dyn PermissionHandle>,
        wiring: SessionWiring,
    ) -> SessionHandle {
        Self::new_session_with_handles_and_max_turns(cwd, sampler, chat, permission, wiring, None)
    }

    pub fn new_session_with_handles_and_max_turns(
        cwd: PathBuf,
        sampler: SamplerHandle,
        chat: ChatStateHandle,
        permission: Arc<dyn PermissionHandle>,
        mut wiring: SessionWiring,
        max_turns: Option<u32>,
    ) -> SessionHandle {
        if let Some(scope) = wiring.workspace_config.authorized_workspace.as_ref() {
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
                if wiring.runtime.delivery_policy.budget().is_some() {
                    event_tx.bind_identity(&session_id, &session_id, &path, 0);
                }
                let event_tx = event_tx.with_policy(wiring.runtime.delivery_policy.clone());
                let _ = event_tx.send(SessionEvent::Notice {
                    text: "session working directory is outside authorized workspace".into(),
                });
                let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                drop(cmd_rx);
                return SessionHandle::from_parts(
                    cmd_tx, event_rx, session_id, cwd, path, permission,
                );
            }
            wiring.workspace_config.policy.policy = wiring
                .workspace_config
                .policy
                .policy
                .clone()
                .with_workspace_path_mode(remote);
        }
        let prepared_boot = take_prepared_boot(&wiring);
        let assemble = wiring.subagents.subagents_enabled
            && wiring.subagents.child_config_resolver.is_some()
            && prepared_boot.is_some();

        let remote_workspace = wiring.workspace_config.workspace.as_ref().map_or_else(
            || wiring.workspace_config.policy.policy.uses_remote_paths(),
            |workspace| !matches!(workspace.namespace(), "native" | "local"),
        );
        let profile = wiring.prompt_profile();
        let (built, slot, root_drainer_slot) = if assemble {
            let slot = AgentControlSlot::new();
            let drainer = AgentInboxDrainerSlot::new();
            if wiring.subagents.inbox_drainer.is_none() {
                wiring.subagents.inbox_drainer =
                    Some(Arc::clone(&drainer) as Arc<dyn AgentInboxDrainer>);
            }
            let built = build_prompt_and_bridge(
                cwd.clone(),
                profile,
                &wiring,
                Some(Arc::clone(&slot)),
                Some(AgentBuildExtras {
                    agents_text: None,
                    agent_paths: None,
                    remote_workspace,
                }),
            );
            (built, Some(slot), Some(drainer))
        } else {
            let built = build_prompt_and_bridge(
                cwd.clone(),
                profile,
                &wiring,
                None,
                Some(AgentBuildExtras {
                    agents_text: None,
                    agent_paths: None,
                    remote_workspace,
                }),
            );
            (built, None, None)
        };
        let boot = session_boot(&sampler, &wiring, max_turns);
        let session_path = chat.path();
        let changes = Some(open_changes_blocking(false, &cwd, &session_path));
        *built
            .bridge
            .file_read_initialization()
            .try_lock()
            .expect("unpublished bridge") = tools::FileReadInitialization::Pending;
        let explicit_config_roles = extract_explicit_custom_roles(&wiring.subagents.role_catalog);
        let mut prepared = finish_session(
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
            explicit_config_roles,
        );
        if let Some(backends) = wiring.workspace_config.backends.as_ref() {
            prepared.handle = prepared
                .handle
                .with_discovery_files(Arc::clone(&backends.discovery_files));
        }
        if assemble {
            if let (Some(subagent_boot), Some(resolver), Some(slot), Some(drainer)) = (
                prepared_boot,
                wiring.subagents.child_config_resolver.clone(),
                slot,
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
        }
        install_disabled_providers(&prepared.handle, &wiring);
        session::start_prepared(prepared)
    }
}

fn install_disabled_providers(handle: &SessionHandle, wiring: &SessionWiring) {
    if let Some(providers) = wiring.routing.disabled_providers.clone() {
        handle.hub().set_disabled_providers(providers);
    }
}

fn install_native(workspace: &WorkspaceIdentity, mut wiring: SessionWiring) -> SessionWiring {
    let lock = wiring
        .workspace_config
        .file_op_lock
        .clone()
        .unwrap_or_else(|| workspace_mutations().lock_for(&"native".into()));
    let files = Arc::new(NativeFileBackend::new(
        workspace.clone(),
        wiring.workspace_config.policy.clone(),
        lock.clone(),
    ));
    wiring.workspace_config.file_op_lock = Some(lock);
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
) -> Option<(
    crate::discovery_backend::RemoteStartupAgentsMd,
    Option<PathBuf>,
)> {
    let backends = wiring.workspace_config.backends.as_ref()?;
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
    let roots = crate::discovery_backend::filter_remote_discovery_roots(
        DiscoveryRoots {
            cwd,
            git_root: git_root.clone(),
            user_dir: wiring.extensions.skill_user_dir.clone(),
            home: wiring.extensions.skill_home.clone(),
            config_dir: wiring.extensions.skill_config_dir.clone(),
        },
        workspace,
    );
    let remote = crate::discovery_backend::read_agents_markdown(
        Arc::clone(&backends.discovery_files),
        workspace,
        &roots,
        CancellationToken::new(),
    )
    .await;
    Some((remote, git_root))
}

async fn prepare_roles(
    wiring: &mut SessionWiring,
    workspace: &WorkspaceIdentity,
    agents_git_root: Option<&Path>,
) -> Vec<String> {
    let cwd = workspace.roots().first().cloned().unwrap_or_default();
    if let Some(backends) = wiring.workspace_config.backends.as_ref() {
        if crate::discovery_backend::uses_explicit_discovery(backends.discovery_files.as_ref()) {
            let roots = crate::discovery_backend::filter_remote_discovery_roots(
                DiscoveryRoots {
                    cwd,
                    git_root: agents_git_root.map(Path::to_path_buf),
                    user_dir: wiring.extensions.skill_user_dir.clone(),
                    home: wiring.extensions.skill_home.clone(),
                    config_dir: wiring.extensions.skill_config_dir.clone(),
                },
                workspace,
            );
            let source = crate::discovery_backend::BackendDiscoverySource::new(
                Arc::clone(&backends.discovery_files),
                CancellationToken::new(),
                crate::discovery_backend::startup_owner(),
            );
            return match agent::discover_custom_roles_with(
                &source,
                &roots,
                &mut wiring.subagents.role_catalog,
            )
            .await
            {
                Ok(outcome) => finish_role_discovery(outcome),
                Err(err) => {
                    tracing::warn!(error = %err.message, "custom role discovery failed");
                    Vec::new()
                }
            };
        }
    }
    if !matches!(workspace.namespace(), "native" | "local") {
        return Vec::new();
    }
    let roots = DiscoveryRoots {
        git_root: tools::git_root(&cwd),
        cwd,
        user_dir: wiring.extensions.skill_user_dir.clone(),
        home: wiring.extensions.skill_home.clone(),
        config_dir: wiring.extensions.skill_config_dir.clone(),
    };
    finish_role_discovery(agent::discover_custom_roles_local(
        &roots,
        &mut wiring.subagents.role_catalog,
    ))
}

fn finish_role_discovery(outcome: agent::RoleDiscoveryOutcome) -> Vec<String> {
    if outcome.had_io_error {
        for diag in &outcome.diagnostics {
            if !outcome.user_notices.contains(diag) {
                tracing::warn!(diagnostic = %diag, "custom role discovery I/O diagnostic");
            }
        }
    }
    outcome.user_notices
}

fn take_sampler_override(wiring: &SessionWiring) -> Option<SamplerHandle> {
    wiring
        .routing
        .sampler_override
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

#[cfg(any(test, feature = "test-support"))]
fn take_prepared_boot(wiring: &SessionWiring) -> Option<SubagentBoot> {
    wiring
        .test_seams
        .prepared_subagent_boot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn take_prepared_boot(_wiring: &SessionWiring) -> Option<SubagentBoot> {
    None
}

#[cfg(any(test, feature = "test-support"))]
fn attach_child_observer(
    mut factory: ChildSessionFactory,
    wiring: &SessionWiring,
) -> ChildSessionFactory {
    if let Some(observe) = wiring.test_seams.child_observer.clone() {
        factory = factory.on_created(move |child| observe(child));
    }
    factory
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn attach_child_observer(
    factory: ChildSessionFactory,
    _wiring: &SessionWiring,
) -> ChildSessionFactory {
    factory
}

#[cfg(any(test, feature = "test-support"))]
fn should_fail_subagent_bind(wiring: &SessionWiring) -> bool {
    wiring.test_seams.fail_subagent_bind
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn should_fail_subagent_bind(_wiring: &SessionWiring) -> bool {
    false
}

fn build_child_factory_from_wiring(
    handle: &SessionHandle,
    wiring: &SessionWiring,
    sessions_dir: PathBuf,
) -> ChildSessionFactory {
    let host_tool_scope = handle
        .tool_bridge()
        .map(|b| b.tool_scope())
        .unwrap_or_else(|| wiring.workspace_config.tool_scope.clone());
    let mut factory = ChildSessionFactory::new(handle.permission(), sessions_dir)
        .with_host_interaction_mode(wiring.prompt.interaction_mode)
        .with_host_tool_scope(host_tool_scope)
        .with_changes_if_absent(handle.changes_ledger())
        .with_task_log_limits(
            wiring.runtime.task_log_limit_bytes,
            wiring.runtime.session_log_limit_bytes,
        )
        .with_delivery(wiring.runtime.delivery_policy.clone())
        .with_resident_budget(wiring.runtime.resident_budget.clone())
        .with_tandrio_home(handle.tandrio_home().map(Path::to_path_buf))
        .with_protected_skill_roots(handle.protected_skill_roots().to_vec())
        .with_small_model(wiring.runtime.small_model.clone());
    if let Some(inherited) = handle.inheritance() {
        factory = factory.with_inherited(inherited);
    }
    if let Some(check) = wiring.subagents.child_turn_admission.clone() {
        factory = factory.with_turn_admission(move |scope| check(scope));
    }
    if let Some(providers) = wiring.routing.disabled_providers.clone() {
        factory = factory.with_disabled_providers(providers);
    }
    if let Some(access) = wiring.routing.sampling_access.clone() {
        factory = factory.with_sampling_access(access);
    }
    if let Some(access) = wiring.runtime.aux_sampling_access.clone() {
        factory = factory.with_aux_sampling_access(access);
    }
    if let Some(client) = wiring.runtime.aux_llm_client.clone() {
        factory = factory.with_aux_llm_client(client);
    }
    if let Some(make) = wiring.subagents.child_sampler_factory.clone() {
        factory = factory.with_sampler_factory(move |config| make(config));
    }
    attach_child_observer(factory, wiring)
}

fn bind_agent_tree_manager(
    handle: &SessionHandle,
    wiring: &SessionWiring,
    boot: SubagentBoot,
    resolver: Arc<dyn ChildConfigResolver>,
    slot: Arc<AgentControlSlot>,
    root_drainer_slot: Arc<AgentInboxDrainerSlot>,
) -> Result<(), HostError> {
    if should_fail_subagent_bind(wiring) {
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
            role_catalog: handle.role_catalog(),
            default_thinking_level: wiring.routing.default_thinking_level,
            max_resident_subagents: wiring.subagents.max_resident_subagents,
            wait_bounds: wiring.subagents.wait_bounds,
            origins: wiring.subagents.subagent_origins.clone(),
        },
    );
    root_drainer_slot.bind(manager.drainer_for_session(&handle.session_id()));
    let control = crate::subagents::root_control(&manager) as Arc<dyn AgentControl>;
    slot.bind(control)
        .map_err(|err| HostError::Resume(err.to_string()))?;
    Ok(())
}

fn session_boot(
    sampler: &SamplerHandle,
    wiring: &SessionWiring,
    max_turns: Option<u32>,
) -> SessionBoot {
    let state = match &wiring.routing.active_route {
        Some(route) => memory_from_parts(
            route.route_name.clone(),
            wiring.routing.provider_scope.clone(),
            route.endpoint.accepts_images,
            route.reasoning,
            thinking_for_snapshot(route, wiring.routing.default_thinking_level),
            route.thinking_map.clone(),
        ),
        None => memory_from_parts(
            String::new(),
            wiring.routing.provider_scope.clone(),
            sampler.accepts_images(),
            false,
            None,
            BTreeMap::new(),
        ),
    };
    SessionBoot {
        state,
        routes: wiring.routing.routes.clone(),
        default_thinking_level: wiring.routing.default_thinking_level,
        startup_route: wiring.routing.startup_route.clone(),
        live_route: wiring.routing.live_route.clone(),
        sampling_blocked: false,
        notices: Vec::new(),
        max_turns,
    }
}

async fn write_new_session_route(
    chat: &ChatStateHandle,
    wiring: &SessionWiring,
) -> Result<(), HostError> {
    if !wiring.routing.persist_new_route {
        return Ok(());
    }
    let Some(active) = &wiring.routing.active_route else {
        return Ok(());
    };
    if active.route_name.is_empty() || active.model_id.is_empty() {
        return Ok(());
    }
    let thinking = thinking_for_snapshot(active, wiring.routing.default_thinking_level);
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
    use agent::PromptProfile;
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wiring_profile_drives_root_and_child() {
        use agent::{InteractionMode, SystemPromptBase};
        use protocol::{ConversationResponse, ToolCall};
        use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
        use std::time::Duration;

        struct FreshChildResolver;

        #[async_trait::async_trait]
        impl ChildConfigResolver for FreshChildResolver {
            async fn resolve(
                &self,
                _: &crate::subagents::PersistedChildConfig,
            ) -> Result<ChildSessionConfig, crate::subagents::ReloadConfigError> {
                Err(crate::subagents::ReloadConfigError::SourceMissing)
            }
        }

        fn response(text: &str, calls: Vec<ToolCall>) -> ScriptedResponse {
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(text, calls),
            }])
        }

        const CUSTOM_BASE: &str = "Custom root prompt from session wiring.";
        const RULE: &str = "Workspace rule from session wiring fixture.";
        const FILE_CONTENT: &str = "File read by the child session.";
        const HEADLESS_NOTICE: &str = "Non-interactive headless run";
        const ACP_NOTICE: &str = "ACP host mode";
        const TIMEOUT: Duration = Duration::from_secs(10);

        for (mode, base, include_agents_md) in [
            (InteractionMode::Headless, SystemPromptBase::Builtin, false),
            (InteractionMode::Acp, SystemPromptBase::Builtin, true),
            (
                InteractionMode::Interactive,
                SystemPromptBase::Custom(CUSTOM_BASE.into()),
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("AGENTS.md"), RULE).unwrap();
            std::fs::write(dir.path().join("probe.txt"), FILE_CONTENT).unwrap();
            let sampler = unused_sampler(ProviderScope::new(
                ApiBackend::ChatCompletions,
                "wiring-profile",
                "gpt-5",
            ));
            let mut route = crate::route_snapshot_from_sampler(&sampler);
            route.route_name = "wiring-profile".into();
            let (root_sampler, root_probe) = scripted_handle(vec![
                response(
                    "",
                    vec![ToolCall {
                        id: "spawn-child".into(),
                        name: "spawn_agent".into(),
                        arguments: serde_json::json!({
                            "task_name": "child",
                            "message": "Check the child tool surface.",
                            "fork_turns": "none",
                        })
                        .to_string(),
                    }],
                ),
                response("Root done.", vec![]),
            ]);
            let child_started = Arc::new(tokio::sync::Notify::new());
            let child_release = Arc::new(tokio::sync::Notify::new());
            let (child_sampler, child_probe) = scripted_handle(vec![
                response(
                    "",
                    vec![ToolCall {
                        id: "child-read".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"target_file": "probe.txt"}).to_string(),
                    }],
                ),
                ScriptedResponse::AtRequestStart {
                    started: Arc::clone(&child_started),
                    release: Arc::clone(&child_release),
                    response: Box::new(response("Child done.", vec![])),
                },
            ]);
            let child = Arc::new(Mutex::new(None));
            let observed_child = Arc::clone(&child);
            let custom_base = matches!(base, SystemPromptBase::Custom(_));
            let wiring = SessionWiring::new(sampler.provider_scope.clone())
                .with_interaction_mode(mode)
                .with_prompt_base(base)
                .with_agents_md(include_agents_md)
                .with_active_route(route.clone())
                .with_route_catalog(vec![route], ThinkingLevel::Medium)
                .with_storage(chat::SessionStorageLayout {
                    root: dir.path().join("sessions"),
                })
                .with_sampler_override(root_sampler)
                .with_child_config_resolver(Arc::new(FreshChildResolver))
                .with_child_sampler_factory(move |_| child_sampler.clone())
                .with_child_observer(move |handle| {
                    *observed_child.lock().unwrap() =
                        Some((handle.session_ref(), handle.tool_bridge().unwrap()));
                });
            let root = AgentHost::new_session(
                dir.path().to_path_buf(),
                sampler,
                Arc::new(AtomicPermission::allow_all()),
                None,
                wiring,
            )
            .await
            .unwrap();

            let prompt = root.submit_prompt("Start a fresh child.".into()).unwrap();
            assert!(matches!(
                tokio::time::timeout(TIMEOUT, prompt.completion)
                    .await
                    .unwrap()
                    .unwrap(),
                crate::TurnOutcome::Completed { .. }
            ));
            let root_requests = root_probe.captured_requests();
            let root_request = root_requests.first().unwrap();
            let Some(ConversationItem::System(system)) = root_request.items.first() else {
                panic!("expected a system prompt in the first root request for {mode:?}");
            };
            assert_eq!(
                system.content.contains(HEADLESS_NOTICE),
                mode == InteractionMode::Headless,
                "{mode:?}"
            );
            assert_eq!(
                system.content.contains(ACP_NOTICE),
                mode == InteractionMode::Acp
            );
            assert_eq!(
                system.content.starts_with(CUSTOM_BASE),
                custom_base,
                "{mode:?}"
            );
            assert_eq!(system.content.contains(RULE), include_agents_md, "{mode:?}");
            let root_can_ask = mode != InteractionMode::Headless;
            assert_eq!(
                root_request
                    .tools
                    .iter()
                    .any(|tool| tool.name == "ask_user"),
                root_can_ask,
                "{mode:?}"
            );
            assert_eq!(
                root.tool_bridge()
                    .unwrap()
                    .callable_tool_names()
                    .contains("ask_user"),
                root_can_ask,
                "{mode:?}"
            );

            tokio::time::timeout(TIMEOUT, child_started.notified())
                .await
                .expect("child should make a sampling request");
            child_release.notify_one();
            let (child, bridge) = child.lock().unwrap().take().unwrap();
            let child_config = child.snapshot_for_fork().await.unwrap().child_config;
            assert_eq!(child_config.prompt_profile.interaction_mode, mode);
            assert_eq!(
                child_config.prompt_profile.include_agents_md,
                include_agents_md
            );
            let child_requests = child_probe.captured_requests();
            let child_request = child_requests.first().unwrap();
            let Some(ConversationItem::System(system)) = child_request.items.first() else {
                panic!("expected a system prompt in the first child request for {mode:?}");
            };
            assert!(system.content.contains("working on a delegated task"));
            assert!(!system.content.contains(CUSTOM_BASE));
            assert_eq!(system.content.contains(RULE), include_agents_md, "{mode:?}");
            assert!(!child_request
                .tools
                .iter()
                .any(|tool| tool.name == "ask_user"));
            assert!(child_request
                .tools
                .iter()
                .any(|tool| tool.name == "read_file"));
            let child_tools = bridge.callable_tool_names();
            assert!(!child_tools.contains("ask_user"), "{mode:?}");
            assert!(child_tools.contains("read_file"), "{mode:?}");
            assert!(child_requests[1].items.iter().any(|item| matches!(
                item,
                ConversationItem::ToolResult(result)
                    if result.tool_call_id == "child-read"
                        && result.ok == Some(true)
                        && result.content.contains(FILE_CONTENT)
            )));
            root.shutdown().await.unwrap();
        }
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
            "gpt-5",
        ))
        .with_policy(policy);
        let sampler = unused_sampler(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "overlay-scope",
            "gpt-5",
        ));
        let handle = AgentHost::new_session_with_max_turns(
            dir.path().to_path_buf(),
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
            "gpt-5",
        ))
        .with_subagents(false)
        .with_tool_scope(scope)
        .with_can_background_bash(false);

        let built = build_prompt_and_bridge(
            std::env::temp_dir(),
            PromptProfile::default(),
            &wiring,
            None,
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
            BTreeSet::from([
                "read_file".to_string(),
                "grep".to_string(),
                "bash".to_string()
            ])
        );
        assert!(!built.bridge.can_background_bash());
        let sys = &built.bundle.system_prompt;
        assert!(sys.contains("# Agent Capabilities"));
        assert!(sys.contains("foreground only"));
        assert!(!sys.contains("write_file"));
        assert!(!sys.contains("get_task_output"));
        assert!(!sys.contains("kill_task"));
        assert!(!sys.contains("block_until_ms"));
        assert!(!sys.contains("# Multi-Agent Coordination"));
        assert!(!sys.contains("spawn_agent"));
        assert!(!sys.contains("- Available roles:"));
        assert!(!sys.contains("- Available models:"));
        assert!(!sys.contains("`worker`:"));

        // Also exercise AgentHost::new_session_with_max_turns with subagents_enabled = false.
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let sampler = unused_sampler(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "caller-scope",
            "gpt-5",
        ));
        let handle = AgentHost::new_session_with_max_turns(
            dir.path().to_path_buf(),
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
        assert!(
            !handle
                .snapshot_for_fork()
                .await
                .unwrap()
                .child_config
                .can_background_bash
        );
        handle.shutdown().await.unwrap();
    }

    #[test]
    fn max_resident_zero_root_excludes_spawn_agent_and_preserves_remaining_coordination_tools() {
        let wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "caller-scope",
            "gpt-5",
        ))
        .with_max_resident_subagents(0);
        let slot = AgentControlSlot::new();
        let built = build_prompt_and_bridge(
            std::env::temp_dir(),
            PromptProfile::default(),
            &wiring,
            Some(slot),
            None,
        );
        let registered: BTreeSet<String> = built
            .bridge
            .tool_definitions()
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(
            !registered.contains("spawn_agent"),
            "max_resident_subagents=0 must not register spawn_agent: {registered:?}"
        );
        for kept in [
            "send_agent_message",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
        ] {
            assert!(
                registered.contains(kept),
                "max_resident_subagents=0 must keep {kept} for resumed tree inspection"
            );
        }
        let sys = &built.bundle.system_prompt;
        assert!(!sys.contains("spawn_agent"), "{sys}");
        assert!(!sys.contains("at most 0 subagents"), "{sys}");
        assert!(!sys.contains("- Available roles:"), "{sys}");
        assert!(!sys.contains("- Available models:"), "{sys}");
        assert!(sys.contains("# Multi-Agent Coordination"), "{sys}");
        assert!(sys.contains("`send_agent_message`:"), "{sys}");
        assert!(sys.contains("`list_agents`:"), "{sys}");
    }

    #[test]
    fn startup_agents_helper_disabled_sets_path_mode_skips_seed_and_omits_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "SHOULD-NOT-BE-READ").unwrap();

        let profile = agent::PromptProfile::default().with_agents_md(false);

        let local_bridge = ToolBridge::mvp();
        let local_prep = prepare_startup_agents_on_bridge(
            &local_bridge,
            StartupAgentsInit {
                cwd: &root,
                profile: &profile,
                user_dir: None,
                session_home: None,
                agents_text: None,
                agent_paths: None,
                workspace_git_root: None,
                remote_workspace: false,
            },
        );
        assert_eq!(local_prep.effective_agents_text, None);
        assert_eq!(local_prep.git_root.as_deref(), Some(root.as_path()));
        assert!(local_prep.is_git_repo);
        assert_eq!(local_bridge.initial_agents_md_paths(), None);

        let remote_bridge = ToolBridge::mvp();
        let remote_prep = prepare_startup_agents_on_bridge(
            &remote_bridge,
            StartupAgentsInit {
                cwd: &root,
                profile: &profile,
                user_dir: None,
                session_home: None,
                agents_text: Some("IGNORED".to_string()),
                agent_paths: Some((vec![root.join("AGENTS.md")], None, vec![root.clone()])),
                workspace_git_root: None,
                remote_workspace: true,
            },
        );
        assert_eq!(remote_prep.effective_agents_text, None);
        assert_eq!(remote_prep.git_root, None);
        assert!(!remote_prep.is_git_repo);
        assert_eq!(remote_bridge.initial_agents_md_paths(), None);
        // Remote path mode must still be enabled even when agents_md is false.
        remote_bridge.restore_agents_md_reminded([root.join("sub/../AGENTS.md")]);
        assert_eq!(
            remote_bridge.reminded_agents_md_paths(),
            vec![root.join("AGENTS.md")]
        );
    }

    #[test]
    fn startup_agents_helper_preread_text_only_keeps_unseeded_and_honors_explicit_no_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "DISK-CONTENT-IGNORED").unwrap();

        let profile = agent::PromptProfile::default();
        let bridge = ToolBridge::mvp();
        let prep = prepare_startup_agents_on_bridge(
            &bridge,
            StartupAgentsInit {
                cwd: &root,
                profile: &profile,
                user_dir: None,
                session_home: None,
                agents_text: Some("PREREAD-ONLY-BODY".to_string()),
                agent_paths: None,
                workspace_git_root: Some(None),
                remote_workspace: false,
            },
        );
        assert_eq!(
            prep.effective_agents_text.as_deref(),
            Some("PREREAD-ONLY-BODY")
        );
        assert_eq!(prep.git_root, None);
        assert!(!prep.is_git_repo);
        assert_eq!(bridge.initial_agents_md_paths(), None);
    }

    #[test]
    fn startup_agents_helper_local_scan_seeds_inlined_overflow_gitignore_and_preserves_none_roots()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("repo");
        let sub = ws.join("sub");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(ws.join(".gitignore"), "ignored_dir/\n").unwrap();
        std::fs::create_dir_all(ws.join("ignored_dir")).unwrap();
        std::fs::write(ws.join("ignored_dir/AGENTS.md"), "IGNORED-RULE").unwrap();

        let user_dir = root.join("user_dir");
        std::fs::create_dir_all(&user_dir).unwrap();
        let user_agents = user_dir.join("AGENTS.md");
        std::fs::write(&user_agents, "USER-DIR-RULE\n").unwrap();

        let ws_agents = ws.join("AGENTS.md");
        std::fs::write(&ws_agents, "REPO-SMALL-RULE\n").unwrap();

        // > 32 KiB pushes sub/AGENTS.md into overflow_paths; it must still be seeded.
        let sub_agents = sub.join("AGENTS.md");
        std::fs::write(&sub_agents, format!("{}\n", "B".repeat(40 * 1024))).unwrap();

        let profile = agent::PromptProfile::default();
        let bridge_with_user = ToolBridge::mvp();
        let prep = prepare_startup_agents_on_bridge(
            &bridge_with_user,
            StartupAgentsInit {
                cwd: &sub,
                profile: &profile,
                user_dir: Some(&user_dir),
                session_home: None,
                agents_text: None,
                agent_paths: None,
                workspace_git_root: None,
                remote_workspace: false,
            },
        );
        let text = prep.effective_agents_text.expect("scanned text");
        assert!(text.contains("USER-DIR-RULE"), "{text}");
        assert!(text.contains("REPO-SMALL-RULE"), "{text}");
        assert!(
            text.contains("exceeded the startup inline budget"),
            "{text}"
        );
        assert_eq!(prep.git_root.as_deref(), Some(ws.as_path()));
        assert!(prep.is_git_repo);
        assert_eq!(
            bridge_with_user.initial_agents_md_paths(),
            Some(std::collections::HashSet::from([
                user_agents.clone(),
                ws_agents.clone(),
                sub_agents.clone(),
            ]))
        );
        assert!(bridge_with_user.is_agents_md_ignored(&ws.join("ignored_dir/AGENTS.md")));

        // Explicit None user_dir must not read user_dir or host ~/.tandrio.
        let bridge_no_user = ToolBridge::mvp();
        let prep_no_user = prepare_startup_agents_on_bridge(
            &bridge_no_user,
            StartupAgentsInit {
                cwd: &sub,
                profile: &profile,
                user_dir: None,
                session_home: None,
                agents_text: None,
                agent_paths: None,
                workspace_git_root: None,
                remote_workspace: false,
            },
        );
        assert!(!prep_no_user
            .effective_agents_text
            .as_deref()
            .unwrap()
            .contains("USER-DIR-RULE"));
        assert!(!bridge_no_user
            .initial_agents_md_paths()
            .unwrap()
            .contains(&user_agents));
    }

    #[test]
    fn startup_agents_helper_remote_empty_discovery_and_missing_discovery_avoid_host_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let host = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(host.join(".git")).unwrap();
        std::fs::write(host.join("AGENTS.md"), "HOST-DECOY-RULE").unwrap();

        let profile = agent::PromptProfile::default();

        // Explicit empty discovery result from backend (seeded with empty paths, git_root = None).
        let remote_empty_bridge = ToolBridge::mvp();
        let prep_empty = prepare_startup_agents_on_bridge(
            &remote_empty_bridge,
            StartupAgentsInit {
                cwd: &host,
                profile: &profile,
                user_dir: None,
                session_home: None,
                agents_text: Some(String::new()),
                agent_paths: Some((Vec::new(), None, vec![host.clone()])),
                workspace_git_root: None,
                remote_workspace: true,
            },
        );
        assert_eq!(prep_empty.effective_agents_text.as_deref(), Some(""));
        assert_eq!(prep_empty.git_root, None);
        assert!(!prep_empty.is_git_repo);
        assert_eq!(
            remote_empty_bridge.initial_agents_md_paths(),
            Some(std::collections::HashSet::new())
        );

        // Remote without discovery result returns Some("") and keeps unseeded state.
        let remote_no_discovery_bridge = ToolBridge::mvp();
        let prep_missing = prepare_startup_agents_on_bridge(
            &remote_no_discovery_bridge,
            StartupAgentsInit {
                cwd: &host,
                profile: &profile,
                user_dir: None,
                session_home: None,
                agents_text: None,
                agent_paths: None,
                workspace_git_root: None,
                remote_workspace: true,
            },
        );
        assert_eq!(prep_missing.effective_agents_text.as_deref(), Some(""));
        assert_eq!(prep_missing.git_root, None);
        assert!(!prep_missing.is_git_repo);
        assert_eq!(remote_no_discovery_bridge.initial_agents_md_paths(), None);
    }

    #[test]
    fn environment_shell_for_bridge_respects_remote_and_backend_capability() {
        struct RemoteBashBackend;
        #[async_trait::async_trait]
        impl tools::CommandBackend for RemoteBashBackend {
            fn shell_capability(&self) -> tools::BackendShell {
                tools::BackendShell::Bash {
                    program: "/opt/remote/bash".into(),
                }
            }
            async fn spawn(
                &self,
                _spec: tools::CommandSpec,
                _cancel: CancellationToken,
            ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
                Ok(Arc::new(tools::IdleCommandHandle))
            }
        }

        let native_bridge = ToolBridge::mvp();
        assert_eq!(
            environment_shell_for_bridge(&native_bridge, true),
            tools::BackendShell::Unknown
        );
        assert_eq!(
            environment_shell_for_bridge(&native_bridge, false),
            tools::resolve_posix_shell().clone()
        );

        let remote_bash_bridge =
            ToolBridge::mvp_with(None, Arc::new(RemoteBashBackend), tools::FileOpLock::new());
        assert_eq!(
            environment_shell_for_bridge(&remote_bash_bridge, true),
            tools::BackendShell::Bash {
                program: "/opt/remote/bash".into(),
            }
        );
    }

    #[test]
    fn session_wiring_grouped_accessors_and_builders_stay_consistent() {
        use crate::aux_model::SmallModelRoute;
        use crate::subagents::{ConfigRef, ConfigSourceRef, ProviderOrigin};
        use agent::{InteractionMode, SystemPromptBase};

        struct NoopResolver;

        #[async_trait::async_trait]
        impl ChildConfigResolver for NoopResolver {
            async fn resolve(
                &self,
                _: &crate::subagents::PersistedChildConfig,
            ) -> Result<ChildSessionConfig, crate::subagents::ReloadConfigError> {
                Err(crate::subagents::ReloadConfigError::SourceMissing)
            }
        }

        let scope = ProviderScope::new(ApiBackend::ChatCompletions, "primary", "gpt-5");
        let defaults = SessionWiring::new(scope.clone());
        assert_eq!(
            defaults.prompt().interaction_mode,
            InteractionMode::Interactive
        );
        assert_eq!(defaults.prompt().permission_mode, PermissionMode::Default);
        assert_eq!(defaults.prompt().prompt_base, SystemPromptBase::Builtin);
        assert!(defaults.prompt().include_agents_md);
        assert!(defaults.prompt().restore_persisted_permission_mode);
        assert_eq!(defaults.routing().provider_scope, scope);
        assert_eq!(
            defaults.routing().default_thinking_level,
            ThinkingLevel::Medium
        );
        assert!(!defaults.routing().persist_new_route);
        assert_eq!(defaults.workspace_config().tool_scope, ToolScope::All);
        assert!(defaults.workspace_config().can_background_bash);
        assert!(defaults.subagents().subagents_enabled);
        assert_eq!(
            defaults.subagents().max_resident_subagents,
            DEFAULT_MAX_RESIDENT_SUBAGENTS
        );
        assert!(defaults.runtime().background_task_auto_wake);

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws1 = WorkspaceIdentity::new("native".into(), root.clone(), vec![]).unwrap();
        let ws2 = WorkspaceIdentity::new("local".into(), root.join("alt"), vec![]).unwrap();

        let files1 = Arc::new(NativeFileBackend::new(
            ws1.clone(),
            SessionPolicy::default(),
            FileOpLock::new(),
        ));
        let backends1 = ToolBackends {
            files: files1.clone(),
            commands: Arc::new(NativeCommandBackend::new()),
            discovery_files: files1,
        };
        let files2 = Arc::new(NativeFileBackend::new(
            ws2.clone(),
            SessionPolicy::default(),
            FileOpLock::new(),
        ));
        let backends2 = ToolBackends {
            files: files2.clone(),
            commands: Arc::new(NativeCommandBackend::new()),
            discovery_files: files2,
        };

        let mut route = crate::route_snapshot_from_sampler(&unused_sampler(scope.clone()));
        route.route_name = "primary".into();
        let mut small_route = route.clone();
        small_route.route_name = "small".into();
        small_route.model_id = "gpt-5-mini".into();
        let live_slot = Arc::new(Mutex::new(route.clone()));

        let user_dir = root.join("user");
        let home_dir = root.join("home");
        let cfg_dir = root.join("cfg");
        let mut origins = SubagentOrigins::default();
        origins.providers.insert(
            "primary".into(),
            ProviderOrigin {
                config_ref: ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: "providers.primary".into(),
                    revision: "rev-1".into(),
                },
                credential_refs: Vec::new(),
            },
        );
        let policy = SessionPolicy {
            writable_roots: vec![root.clone()],
            ..SessionPolicy::default()
        };
        let restricted_scope = ToolScope::AllowSet(BTreeSet::from(["read_file".into()]));

        let mut wiring = SessionWiring::new(scope.clone())
            .with_interaction_mode(InteractionMode::Acp)
            .with_permission_mode(PermissionMode::AcceptEdits)
            .with_prompt_base(SystemPromptBase::Custom("custom base".into()))
            .with_agents_md(false)
            .with_restore_persisted_permission_mode(false)
            .with_route_catalog(vec![route.clone()], ThinkingLevel::High)
            .with_route_slots(route.clone(), Arc::clone(&live_slot))
            .with_active_route(route.clone())
            .with_persisted_routes(true)
            .with_backends(ws1.clone(), backends1.clone())
            .with_policy(policy)
            .with_tool_scope(restricted_scope.clone())
            .with_can_background_bash(false)
            .with_skill_roots(
                Some(user_dir.clone()),
                Some(home_dir.clone()),
                Some(cfg_dir.clone()),
            )
            .with_subagent_origins(origins.clone())
            .with_child_config_resolver(Arc::new(NoopResolver))
            .with_max_resident_subagents(2)
            .with_subagents(false)
            .with_small_model(SmallModelRoute::Available(small_route.clone()))
            .with_task_log_limits(Some(1024), Some(2048))
            .with_background_task_auto_wake(false);

        assert_eq!(wiring.prompt().interaction_mode, InteractionMode::Acp);
        assert_eq!(wiring.prompt().permission_mode, PermissionMode::AcceptEdits);
        assert_eq!(
            wiring.prompt().prompt_base,
            SystemPromptBase::Custom("custom base".into())
        );
        assert!(!wiring.prompt().include_agents_md);
        assert!(!wiring.prompt().restore_persisted_permission_mode);

        assert_eq!(wiring.routing().provider_scope, scope);
        assert_eq!(wiring.routing().routes.len(), 1);
        assert_eq!(wiring.routing().routes[0].route_name, "primary");
        assert_eq!(wiring.routing().default_thinking_level, ThinkingLevel::High);
        assert_eq!(
            wiring
                .routing()
                .startup_route
                .as_ref()
                .map(|r| r.route_name.as_str()),
            Some("primary")
        );
        assert!(Arc::ptr_eq(
            wiring.routing().live_route.as_ref().unwrap(),
            &live_slot
        ));
        assert_eq!(
            wiring
                .routing()
                .active_route
                .as_ref()
                .map(|r| r.route_name.as_str()),
            Some("primary")
        );
        assert!(wiring.routing().persist_new_route);

        assert_eq!(
            wiring.workspace_config().policy.writable_roots,
            vec![root.clone()]
        );
        assert_eq!(wiring.workspace_config().tool_scope, restricted_scope);
        assert!(!wiring.workspace_config().can_background_bash);
        assert_eq!(wiring.workspace_config().workspace.as_ref(), Some(&ws1));
        assert_eq!(
            wiring.workspace_config().authorized_workspace.as_ref(),
            Some(&ws1)
        );
        assert!(Arc::ptr_eq(
            &wiring.workspace_config().backends.as_ref().unwrap().files,
            &backends1.files
        ));

        assert_eq!(wiring.extensions().skill_user_dir.as_ref(), Some(&user_dir));
        assert_eq!(wiring.extensions().skill_home.as_ref(), Some(&home_dir));
        assert_eq!(
            wiring.extensions().skill_config_dir.as_ref(),
            Some(&cfg_dir)
        );

        assert!(!wiring.subagents().subagents_enabled);
        assert_eq!(wiring.subagents().max_resident_subagents, 2);
        assert_eq!(&wiring.subagents().subagent_origins, &origins);
        assert!(wiring.subagents().child_config_resolver.is_some());

        assert!(matches!(
            &wiring.runtime().small_model,
            SmallModelRoute::Available(r) if r.route_name == "small" && r.model_id == "gpt-5-mini"
        ));
        assert_eq!(wiring.runtime().task_log_limit_bytes, Some(1024));
        assert_eq!(wiring.runtime().session_log_limit_bytes, Some(2048));
        assert!(!wiring.runtime().background_task_auto_wake);

        // Mutate via *_mut() and verify existing getters and grouped readers reflect new values.
        wiring.prompt_mut().interaction_mode = InteractionMode::Headless;
        wiring.prompt_mut().prompt_base = SystemPromptBase::Builtin;
        wiring.prompt_mut().include_agents_md = true;
        assert_eq!(
            wiring.prompt_profile(),
            PromptProfile {
                base: SystemPromptBase::Builtin,
                interaction_mode: InteractionMode::Headless,
                include_agents_md: true,
            }
        );

        let new_user_dir = root.join("user-2");
        wiring.extensions_mut().skill_user_dir = Some(new_user_dir.clone());
        assert_eq!(
            wiring.extensions().skill_user_dir.as_ref(),
            Some(&new_user_dir)
        );

        let mut updated_route = route.clone();
        updated_route.route_name = "secondary".into();
        wiring.routing_mut().active_route = Some(updated_route);
        assert_eq!(
            wiring
                .routing()
                .active_route
                .as_ref()
                .map(|r| r.route_name.as_str()),
            Some("secondary")
        );

        wiring.workspace_config_mut().tool_scope = ToolScope::All;
        wiring.workspace_config_mut().workspace = Some(ws2.clone());
        wiring.workspace_config_mut().backends = Some(backends2.clone());
        assert_eq!(wiring.tool_scope(), &ToolScope::All);
        assert_eq!(wiring.workspace(), Some(&ws2));
        assert!(Arc::ptr_eq(
            &wiring.backends().unwrap().files,
            &backends2.files
        ));

        let mut updated_origins = SubagentOrigins::default();
        updated_origins.mcp.insert(
            "docs".into(),
            ConfigRef {
                source: ConfigSourceRef::Ephemeral,
                selector: "mcp.docs".into(),
                revision: "rev-2".into(),
            },
        );
        wiring.subagents_mut().child_config_resolver = None;
        wiring.subagents_mut().subagent_origins = updated_origins.clone();
        assert!(wiring.child_config_resolver().is_none());
        assert_eq!(wiring.subagent_origins(), &updated_origins);

        wiring.runtime_mut().small_model = SmallModelRoute::Unconfigured;
        wiring.runtime_mut().task_log_limit_bytes = Some(4096);
        assert!(matches!(
            wiring.small_model(),
            SmallModelRoute::Unconfigured
        ));
        assert_eq!(wiring.runtime().task_log_limit_bytes, Some(4096));
    }
}
