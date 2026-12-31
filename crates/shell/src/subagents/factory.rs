use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent::RoleCatalog;
use protocol::{ConversationItem, ThinkingLevel};
use sampler::SamplerHandle;
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{AgentControl, FileOpLock, ForkTurns, PermissionHandle, SessionPolicy, SubagentError};

use super::fork::{
    build_child_config_for_spawn_with_source, build_child_initial_items_with_rows,
    build_fork_restrictions_summary, copy_inherited_images_nofollow_with_roots,
    items_have_path_images, preflight_child_request, preview_child_agent_surface_with,
    resolve_child_route_and_effort_with_source, resolve_role, tighten_session_policy,
    ChildBridgeOverrides,
};
use super::permission::ChildPermissionHandle;
use super::{
    CallerTaintSession, ChildSessionConfig, ForkRequestSurface, PersistedSessionPolicy,
    SubagentOrigins,
};
use crate::host::{
    build_child_bridge_overrides, finish_child_session, load_child_chat, prepare_child_discovery,
    ChildChatStartup, ChildSessionWiring,
};
use crate::session::{AgentEventCorrelation, AgentInboxDrainer, SessionHandle};
use crate::HostError;

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnPause {
    BeforeTaint,
    BeforeFactoryReturn,
    /// Cancellation observed while the real factory operation has not handed off.
    CancelledFactoryBeforeHandoff,
    /// A parent stop captured its runtime IDs before late factory handoff.
    AfterStopRuntimeSnapshot,
    BeforeStopReplyConsume,
    AfterStopReplySent,
    AfterActorCreated,
    BeforeInitialSubmit,
    AfterAcceptBeforeCommit,
    /// Reload child shutdown has completed; its uncommitted cancellation notice is next.
    ReloadStoppedBeforeCancelledNotice,
    /// Mark command is queued and its receipt has not been observed.
    AfterTaintQueued,
    /// Initial submit is queued and its accept receipt has not been observed.
    BeforeAcceptObserve,
    /// Cancel won and the accept receiver is still open. `try_recv` here is empty.
    CancelledAcceptBeforeClose,
    /// Cancel won and the accept receiver has been closed.
    CancelledAcceptAfterClose,
    /// Records have been scanned, before assembling a list snapshot.
    BeforeListMerge,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct SpawnTestGate {
    pub pause_at: SpawnPause,
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
    pub entered_count: Arc<AtomicUsize>,
}

#[cfg(any(test, feature = "test-support"))]
impl SpawnTestGate {
    pub fn new(phase: SpawnPause) -> Self {
        Self {
            pause_at: phase,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            entered_count: Arc::new(AtomicUsize::new(0)),
        }
    }
}

pub(crate) type ChildSamplerFactory =
    Arc<dyn Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync>;
#[cfg(any(test, feature = "test-support"))]
pub(crate) type ChildSessionObserver = Arc<dyn Fn(&SessionHandle) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedChildArtifacts {
    pub session_id: String,
    pub session_path: PathBuf,
    pub images_dir: PathBuf,
}

pub struct StagedSpawnFilesGuard {
    session_path: PathBuf,
    images_dir: PathBuf,
    disarmed: bool,
}

impl StagedSpawnFilesGuard {
    pub fn new(session_path: PathBuf, images_dir: PathBuf) -> Self {
        Self {
            session_path,
            images_dir,
            disarmed: false,
        }
    }

    pub fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for StagedSpawnFilesGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            remove_staged_artifacts_sync(&self.session_path, &self.images_dir);
        }
    }
}

pub(crate) fn remove_staged_artifacts_sync(session_path: &Path, images_dir: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(images_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let _ = std::fs::remove_file(images_dir);
        } else {
            let _ = std::fs::remove_dir_all(images_dir);
        }
    }
    if let Some(stem) = session_path.file_stem().and_then(|s| s.to_str()) {
        let fork_surface = session_path.with_file_name(format!("{stem}.fork_surface.json"));
        let _ = std::fs::remove_file(fork_surface);
    }
    for path in chat::session_artifact_paths(session_path) {
        let _ = std::fs::remove_file(path);
    }
}

pub type WaitingNotifier = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct SpawnRequest {
    pub parent_cache_lineage: chat::CacheLineage,
    pub parent_cache_seed: Option<String>,
    pub parent_config: ChildSessionConfig,
    pub parent_origins: SubagentOrigins,
    pub parent_items: Vec<ConversationItem>,
    pub parent_is_mid_turn: bool,
    pub parent_session_path: PathBuf,
    pub parent_session_id: String,
    pub parent_path: String,
    pub root_session_id: String,
    pub agent_path: String,
    pub initial_task: String,
    pub agent_type: Option<String>,
    pub fork_turns: ForkTurns,
    pub fork_surface: Option<ForkRequestSurface>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub role_catalog: RoleCatalog,
    pub shared_role_catalog: Option<Arc<std::sync::RwLock<RoleCatalog>>>,
    pub default_thinking_level: ThinkingLevel,
    pub live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    pub caller_taint: Option<Arc<CallerTaintSession>>,
    pub inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
    pub waiting_counter: Option<Arc<AtomicUsize>>,
    pub waiting_notifier: Option<WaitingNotifier>,
    pub child_control_slot: Option<Arc<dyn AgentControl>>,
}

#[derive(Clone, Debug)]
pub struct SpawnedChild {
    pub(crate) pending_task_cache_key: Option<chat::PendingTaskCacheKey>,
    pub config: ChildSessionConfig,
    pub artifacts: StagedChildArtifacts,
}

#[derive(Clone)]
pub struct ReloadRequest {
    pub pending_task_cache_key: Option<chat::PendingTaskCacheKey>,
    pub config: ChildSessionConfig,
    pub origins: SubagentOrigins,
    pub session_path: PathBuf,
    pub root_session_id: String,
    pub parent_session_id: String,
    pub session_id: String,
    pub agent_path: String,
    pub role_catalog: RoleCatalog,
    pub shared_role_catalog: Option<Arc<std::sync::RwLock<RoleCatalog>>>,
    pub live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    pub caller_taint: Option<Arc<CallerTaintSession>>,
    pub inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
    pub waiting_counter: Option<Arc<AtomicUsize>>,
    pub waiting_notifier: Option<WaitingNotifier>,
    pub child_control_slot: Option<Arc<dyn AgentControl>>,
}

struct FactoryHooks {
    sampler_factory: Mutex<Option<ChildSamplerFactory>>,
    #[cfg(any(test, feature = "test-support"))]
    on_created: Mutex<Option<ChildSessionObserver>>,
    #[cfg(any(test, feature = "test-support"))]
    create_count: AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    fail_remaining: AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    shutdown_before_return: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    return_gate: Mutex<Option<SpawnTestGate>>,
}

impl FactoryHooks {
    fn new() -> Self {
        Self {
            sampler_factory: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            on_created: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            create_count: AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            fail_remaining: AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            shutdown_before_return: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            return_gate: Mutex::new(None),
        }
    }
}

/// Puts a child handle back into the supervisor slot if this future is dropped mid-await.
#[cfg(any(test, feature = "test-support"))]
struct ReturnToSlot {
    slot: Arc<Mutex<Option<SessionHandle>>>,
    handle: Option<SessionHandle>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ReturnToSlot {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            *self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
        }
    }
}

/// A dormant factory borrows its live channel's admission. The receiver and
/// exact source claims own it; keeping a factory after shutdown must not pin it.
#[derive(Clone)]
enum FactoryDelivery {
    Native,
    Reliable(Arc<protocol::ContentBudget>),
    Prepared(
        Arc<protocol::ContentBudget>,
        std::sync::Weak<crate::EventProcessingAdmission>,
    ),
    Completion(
        Arc<protocol::ContentBudget>,
        std::sync::Weak<crate::ChildCompletionAdmission>,
    ),
}
impl FactoryDelivery {
    fn from_policy(policy: crate::EventDeliveryPolicy) -> Self {
        match policy {
            crate::EventDeliveryPolicy::Native => Self::Native,
            crate::EventDeliveryPolicy::Reliable(budget) => Self::Reliable(budget),
            crate::EventDeliveryPolicy::ReliablePrepared(budget, admission) => {
                Self::Prepared(budget, Arc::downgrade(&admission))
            }
            crate::EventDeliveryPolicy::ReliableCompletion(budget, admission) => {
                Self::Completion(budget, Arc::downgrade(&admission))
            }
        }
    }
    fn policy(&self) -> Result<crate::EventDeliveryPolicy, HostError> {
        let closed = || HostError::Resume("parent event processing is closed".into());
        Ok(match self {
            Self::Native => crate::EventDeliveryPolicy::Native,
            Self::Reliable(budget) => crate::EventDeliveryPolicy::Reliable(budget.clone()),
            Self::Prepared(budget, admission) => crate::EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.upgrade().ok_or_else(closed)?,
            ),
            Self::Completion(budget, admission) => crate::EventDeliveryPolicy::ReliableCompletion(
                budget.clone(),
                admission.upgrade().ok_or_else(closed)?,
            ),
        })
    }
}

#[derive(Clone)]
pub struct ChildSessionFactory {
    pub(crate) root_cache_switch: crate::aux_model::RootPromptCacheSwitch,
    turn_admission: Option<crate::session::ChildTurnAdmission>,
    resident_budget: Option<Arc<protocol::ContentBudget>>,
    permission: Arc<dyn PermissionHandle>,
    sessions_dir: PathBuf,
    hooks: Arc<FactoryHooks>,
    changes: Option<Arc<crate::ChangesLedger>>,
    inherited: Option<crate::SessionInheritance>,
    delivery: FactoryDelivery,
    sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    aux_sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    disabled_providers: Option<Arc<crate::session::DisabledProviderReader>>,
    task_log_limit_bytes: Option<u64>,
    session_log_limit_bytes: Option<u64>,
    tandrio_home: Option<PathBuf>,
    protected_skill_roots: Vec<PathBuf>,
    small_model: crate::aux_model::SmallModelSlot,
    aux_llm_client: Option<Arc<dyn crate::aux_model::AuxLlmClient>>,
    host_interaction_mode: agent::InteractionMode,
    host_tool_scope: tools::ToolScope,
    service_handoff: bool,
    workspace_trust_source: Option<Arc<dyn crate::WorkspaceTrustSource>>,
}

impl ChildSessionFactory {
    pub fn new(permission: Arc<dyn PermissionHandle>, sessions_dir: PathBuf) -> Self {
        Self {
            root_cache_switch: Default::default(),
            resident_budget: None,
            turn_admission: None,
            permission,
            sessions_dir,
            hooks: Arc::new(FactoryHooks::new()),
            changes: None,
            inherited: None,
            delivery: FactoryDelivery::Native,
            sampling_access: None,
            aux_sampling_access: None,
            disabled_providers: None,
            task_log_limit_bytes: None,
            session_log_limit_bytes: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            small_model: crate::aux_model::SmallModelSlot::new(
                crate::aux_model::SmallModelRoute::Unconfigured,
            ),
            aux_llm_client: None,
            host_interaction_mode: agent::InteractionMode::Interactive,
            host_tool_scope: tools::ToolScope::All,
            service_handoff: false,
            workspace_trust_source: None,
        }
    }

    pub fn with_tandrio_home(mut self, tandrio_home: Option<PathBuf>) -> Self {
        self.tandrio_home = tandrio_home;
        self
    }

    pub fn with_protected_skill_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.protected_skill_roots = roots;
        self
    }

    pub fn with_small_model(mut self, small_model: crate::aux_model::SmallModelRoute) -> Self {
        self.small_model = crate::aux_model::SmallModelSlot::new(small_model);
        self
    }

    pub(crate) fn with_small_model_slot(mut self, slot: crate::aux_model::SmallModelSlot) -> Self {
        self.small_model = slot;
        self
    }

    fn is_provider_disabled(&self, provider: &str) -> bool {
        let Some(reader) = &self.disabled_providers else {
            return false;
        };
        let mut disabled = false;
        reader(&mut |set| {
            disabled = set.contains(provider);
        });
        disabled
    }

    fn effective_small_model(
        &self,
        routes: &[crate::session::RouteSnapshot],
    ) -> crate::aux_model::SmallModelRoute {
        let small_model = self.small_model.get();
        let crate::aux_model::SmallModelRoute::Available(route) = &small_model else {
            return small_model;
        };
        if self.is_provider_disabled(&route.route_name) {
            return crate::aux_model::SmallModelRoute::UnavailableInConnection {
                provider: route.route_name.clone(),
                model: route.model_id.clone(),
            };
        }
        if !routes.is_empty() {
            if let Some(updated) = routes
                .iter()
                .find(|r| r.route_name == route.route_name && r.model_id == route.model_id)
            {
                return crate::aux_model::SmallModelRoute::Available(updated.clone());
            }
            return crate::aux_model::SmallModelRoute::UnavailableInConnection {
                provider: route.route_name.clone(),
                model: route.model_id.clone(),
            };
        }
        crate::aux_model::SmallModelRoute::Available(route.clone())
    }

    pub(super) fn allows_subagent_grade_for(
        &self,
        routes: &[crate::session::RouteSnapshot],
    ) -> bool {
        self.effective_small_model(routes)
            .allows_subagent_grade(self.sampling_access.as_deref())
    }

    pub(super) fn spawn_models_for_routes(
        &self,
        routes: &[crate::session::RouteSnapshot],
    ) -> super::model::SpawnModels {
        let effective = self.effective_small_model(routes);
        if effective.allows_subagent_grade(self.sampling_access.as_deref()) {
            super::model::SpawnModels::configured(&effective)
        } else {
            Default::default()
        }
    }

    pub fn with_aux_llm_client(mut self, client: Arc<dyn crate::aux_model::AuxLlmClient>) -> Self {
        self.aux_llm_client = Some(client);
        self
    }

    pub fn with_host_interaction_mode(mut self, mode: agent::InteractionMode) -> Self {
        self.host_interaction_mode = mode;
        self
    }

    pub fn with_host_tool_scope(mut self, scope: tools::ToolScope) -> Self {
        self.host_tool_scope = scope;
        self
    }

    pub(crate) fn with_service_handoff(mut self, enabled: bool) -> Self {
        self.service_handoff = enabled;
        self
    }

    pub(crate) fn enforce_host_constraints(&self, config: &mut ChildSessionConfig) {
        config.service_handoff = self.service_handoff;
        config.prompt_profile.interaction_mode = self.host_interaction_mode;
        config.effective_tool_scope = config
            .effective_tool_scope
            .without_tool("ask_user")
            .intersect(&self.host_tool_scope);
        config
            .reload_spec
            .definition
            .sync_from_prompt_profile(&config.prompt_profile);
        config.can_background_bash &=
            super::fork::supports_background_bash(&config.effective_tool_scope);
        config.reload_spec.can_background_bash = config.can_background_bash;
        config.effective_tool_scope = super::fork::tighten_scope_for_background_bash(
            config.effective_tool_scope.clone(),
            config.can_background_bash,
        );
        config.reload_spec.effective_tool_scope = config.effective_tool_scope.clone();
    }

    pub fn with_resident_budget(mut self, budget: Option<Arc<protocol::ContentBudget>>) -> Self {
        self.resident_budget = budget;
        self
    }

    pub fn with_sampling_access(mut self, access: Arc<dyn sampler::SamplingAccess>) -> Self {
        self.sampling_access = Some(access);
        self
    }

    pub fn with_aux_sampling_access(mut self, access: Arc<dyn sampler::SamplingAccess>) -> Self {
        self.aux_sampling_access = Some(access);
        self
    }

    pub fn with_disabled_providers(
        mut self,
        providers: Arc<crate::session::DisabledProviderReader>,
    ) -> Self {
        self.disabled_providers = Some(providers);
        self
    }

    pub fn with_inherited(mut self, inherited: crate::SessionInheritance) -> Self {
        self.inherited = Some(inherited);
        self
    }

    pub fn with_workspace_trust_source(
        mut self,
        source: Arc<dyn crate::WorkspaceTrustSource>,
    ) -> Self {
        self.workspace_trust_source = Some(source);
        self
    }

    pub fn with_delivery(mut self, delivery: crate::EventDeliveryPolicy) -> Self {
        self.delivery = FactoryDelivery::from_policy(delivery);
        self
    }

    pub fn with_task_log_limits(
        mut self,
        task_log_limit_bytes: Option<u64>,
        session_log_limit_bytes: Option<u64>,
    ) -> Self {
        self.task_log_limit_bytes = task_log_limit_bytes;
        self.session_log_limit_bytes = session_log_limit_bytes;
        self
    }

    pub fn with_changes(mut self, ledger: Arc<crate::ChangesLedger>) -> Self {
        self.changes = Some(ledger);
        self
    }

    pub(crate) fn with_changes_if_absent(self, ledger: Option<Arc<crate::ChangesLedger>>) -> Self {
        if self.changes.is_some() {
            return self;
        }
        match ledger {
            Some(ledger) => self.with_changes(ledger),
            None => self,
        }
    }

    pub fn with_turn_admission<F>(mut self, check: F) -> Self
    where
        F: Fn(&protocol::ProviderScope) -> Result<(), String> + Send + Sync + 'static,
    {
        self.turn_admission = Some(Arc::new(check));
        self
    }

    pub fn with_sampler_factory<F>(self, factory: F) -> Self
    where
        F: Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync + 'static,
    {
        *self
            .hooks
            .sampler_factory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(factory));
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn on_created<F>(self, hook: F) -> Self
    where
        F: Fn(&SessionHandle) + Send + Sync + 'static,
    {
        *self
            .hooks
            .on_created
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(hook));
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn create_count(&self) -> usize {
        self.hooks.create_count.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_creates(&self, count: usize) {
        self.hooks.fail_remaining.store(count, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn shutdown_child_before_return(&self, enabled: bool) {
        self.hooks
            .shutdown_before_return
            .store(enabled, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_return_gate(&self, gate: Option<SpawnTestGate>) {
        *self
            .hooks
            .return_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = gate;
    }

    pub async fn create(
        &self,
        req: SpawnRequest,
    ) -> Result<(SessionHandle, SpawnedChild), SubagentError> {
        let slot = Arc::new(Mutex::new(None));
        let spawned = self
            .create_tracked(req, Arc::clone(&slot), None, None)
            .await?;
        let handle = slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        Ok((handle, spawned))
    }

    /// Spawn path:
    /// 1. Allocate `(child_session_id, child_session_path)` first and guard `.jsonl` + `.jsonl.images/`.
    /// 2. Build `initial_items` with real `child_session_id`, copy images via `copy_nofollow`, and run deterministic preflight.
    /// 3. Pass `&mut ChildSessionConfig` (with `initial_items = Some(...)`) to `start` -> `load_child_chat`.
    pub(crate) async fn create_tracked(
        &self,
        req: SpawnRequest,
        slot: Arc<Mutex<Option<SessionHandle>>>,
        staged_slot: Option<Arc<Mutex<Option<StagedChildArtifacts>>>>,
        parent_reads: Option<crate::session::file_read_history::ForkReadHistory>,
    ) -> Result<SpawnedChild, SubagentError> {
        self.record_create();
        if self.take_injected_failure() {
            return Err(SubagentError::Runtime(
                "injected child create failure".into(),
            ));
        }

        let role = resolve_role(&req.role_catalog, req.agent_type.as_deref())?;
        let (route, thinking_level, route_from_catalog) =
            resolve_child_route_and_effort_with_source(
                &req.parent_config.route,
                req.parent_config.thinking_level,
                &req.parent_config.routes,
                &role,
                req.fork_turns,
                req.model.as_deref(),
                req.reasoning_effort.as_deref(),
                req.default_thinking_level,
            )?;

        chat::ensure_private_session_dir(&self.sessions_dir).map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot create subagents directory {}: {err}",
                self.sessions_dir.display()
            ))
        })?;
        let (child_session_id, child_session_path) = chat::create_session_file(&self.sessions_dir)
            .map_err(|err| {
                SubagentError::Persistence(format!(
                    "cannot create child session file in {}: {err}",
                    self.sessions_dir.display()
                ))
            })?;
        let child_images_dir = chat::image_dir_for(&child_session_path);
        let mut files_guard =
            StagedSpawnFilesGuard::new(child_session_path.clone(), child_images_dir.clone());
        let artifacts = StagedChildArtifacts {
            session_id: child_session_id.clone(),
            session_path: child_session_path.clone(),
            images_dir: child_images_dir.clone(),
        };
        if let Some(ref staged) = staged_slot {
            *staged
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(artifacts.clone());
        }

        let mut config = build_child_config_for_spawn_with_source(
            &req.parent_config,
            &req.parent_origins,
            role.clone(),
            req.fork_turns,
            route.clone(),
            thinking_level,
            req.live_root_policy.as_ref(),
            route_from_catalog,
            req.fork_surface.clone(),
            req.reasoning_effort.is_some(),
        );
        self.enforce_host_constraints(&mut config);
        prepare_child_discovery(&mut config, self.inherited.as_ref())
            .await
            .map_err(|err| match err {
                HostError::Io(e) => SubagentError::Persistence(format!(
                    "cannot prepare child discovery for {}: {e}",
                    child_session_path.display()
                )),
                HostError::Chat(e) => SubagentError::Persistence(format!(
                    "cannot prepare child discovery for {}: {e}",
                    child_session_path.display()
                )),
                other => SubagentError::Runtime(other.to_string()),
            })?;
        let overrides = build_child_bridge_overrides(&config, self.inherited.as_ref())
            .await
            .map_err(|err| match err {
                HostError::Io(e) => SubagentError::Persistence(format!(
                    "cannot initialize child tool overrides for {}: {e}",
                    child_session_path.display()
                )),
                HostError::Chat(e) => SubagentError::Persistence(format!(
                    "cannot initialize child tool overrides for {}: {e}",
                    child_session_path.display()
                )),
                other => SubagentError::Runtime(other.to_string()),
            })?;
        let (child_system_prompt, child_env_context, tool_defs) = if let Some(ref surface) =
            config.fork_surface
        {
            let env = surface
                .inherited_environment_context
                .clone()
                .or_else(|| {
                    req.parent_items.iter().find_map(|item| match item {
                        ConversationItem::User(u) if item.is_environment_context() => {
                            Some(u.content.clone())
                        }
                        _ => None,
                    })
                })
                .unwrap_or_else(|| {
                    preview_child_agent_surface_with(
                        &config,
                        &req.agent_path,
                        &req.role_catalog,
                        req.child_control_slot.clone(),
                        self.allows_subagent_grade_for(&config.routes),
                        overrides.clone(),
                    )
                    .1
                });
            (
                surface.effective_system_prompt.clone(),
                env,
                surface.tool_specs.clone(),
            )
        } else {
            let (preview, preview_bridge) = super::fork::build_child_tool_bridge_and_prompt_with(
                &config,
                tools::FileOpLock::new(),
                &req.agent_path,
                &req.role_catalog,
                req.child_control_slot.clone(),
                self.allows_subagent_grade_for(&config.routes),
                overrides.clone(),
            );
            let preview_sys = preview.system_prompt;
            let preview_env = preview.environment_context;
            let preview_tools = preview_bridge.tool_definitions();
            if req.fork_turns == ForkTurns::All {
                let parent_sys = req
                    .parent_items
                    .first()
                    .and_then(|item| match item {
                        ConversationItem::System(s) => Some(s.content.clone()),
                        _ => None,
                    })
                    .unwrap_or(preview_sys);
                let parent_env = req
                    .parent_items
                    .iter()
                    .find_map(|item| match item {
                        ConversationItem::User(u) if item.is_environment_context() => {
                            Some(u.content.clone())
                        }
                        _ => None,
                    })
                    .unwrap_or(preview_env);
                let mut synthesized = ForkRequestSurface {
                    origins: None,
                    effective_system_prompt: parent_sys.clone(),
                    system_spans: Vec::new(),
                    tool_specs: preview_tools.clone(),
                    inherited_environment_context: Some(parent_env.clone()),
                    effective_route: config.reload_spec.route.clone(),
                    effective_thinking_level: config.thinking_level,
                };
                synthesized.capture_origins(&preview_bridge.snapshot(), None);
                config.fork_surface = Some(synthesized);
                (parent_sys, parent_env, preview_tools)
            } else {
                (preview_sys, preview_env, preview_tools)
            }
        };
        let restrictions = build_fork_restrictions_summary(&config);
        let no_exclusions = std::collections::BTreeSet::new();
        let excluded_prompt_indexes = parent_reads
            .as_ref()
            .map_or(&no_exclusions, |reads| reads.excluded_prompt_indexes());
        let (mut initial_items, copied_rows) = build_child_initial_items_with_rows(
            child_system_prompt,
            child_env_context,
            &req.agent_path,
            &child_session_id,
            &role.name,
            &req.initial_task,
            req.fork_turns,
            &req.parent_items,
            excluded_prompt_indexes,
            req.parent_is_mid_turn,
            restrictions.as_deref(),
        )?;
        if req.fork_turns == ForkTurns::All {
            if let Some(ref mut surface) = config.fork_surface {
                // Embedders can supply a declaration-only parent surface. Keep
                // unknown origins unknown even if this child registers a namesake.
                if surface.origins.is_none() {
                    let parent = surface.clone();
                    let snapshot = tools::ToolSnapshot::default()
                        .with_tools_config(config.reload_spec.tools_config.clone());
                    surface.capture_origins(&snapshot, Some(&parent));
                }
                if let Some(table) = surface.origins.as_mut() {
                    let Some(ConversationItem::SystemReminder(reminder)) = initial_items.last()
                    else {
                        return Err(SubagentError::Runtime("missing child fork boundary".into()));
                    };
                    table.bind(
                        &child_session_id,
                        super::fork::stable_prefix_len(&initial_items[..initial_items.len() - 1]),
                        &reminder.content,
                    );
                }
                let store = super::store::SubagentStore::open_directory(self.sessions_dir.clone())?;
                let surface_path = store.write_fork_surface(&child_session_id, surface)?;
                config.reload_spec.fork_surface_path = Some(surface_path);
            }
        }
        let needs_parent_client_backfill = initial_items.iter().any(|item| {
            matches!(
                item,
                ConversationItem::User(u) if u.client_message.is_some() && u.user_authored_text.is_none()
            )
        });
        if needs_parent_client_backfill {
            let parent_path = req.parent_session_path.clone();
            initial_items = tokio::task::spawn_blocking(move || {
                if let Ok(store) = chat::ClientContentStore::open(&parent_path) {
                    for item in &mut initial_items {
                        if let ConversationItem::User(u) = item {
                            if u.client_message.is_some() && u.user_authored_text.is_none() {
                                use crate::aux_model::ExtractedUserText;
                                u.user_authored_text =
                                    match crate::aux_model::extract_user_text_status_with_store(
                                        u,
                                        Some(&store),
                                    ) {
                                        ExtractedUserText::Text(text) => Some(text),
                                        ExtractedUserText::Empty => Some(String::new()),
                                        ExtractedUserText::Unavailable => None,
                                    };
                            }
                        }
                    }
                }
                initial_items
            })
            .await
            .map_err(|err| SubagentError::Runtime(format!("fork backfill failed: {err}")))?;
        }
        let (inherited_reads, fork_identities) = if let Some(reads) = parent_reads {
            reads.inherited(&copied_rows, &mut initial_items, req.parent_is_mid_turn)
        } else {
            crate::session::file_read_history::restrict_copied_file_reads(
                &copied_rows,
                &mut initial_items,
                &Default::default(),
            );
            Default::default()
        };
        if items_have_path_images(&initial_items) {
            let parent_session_path = req.parent_session_path.clone();
            let child_images_dir_for_copy = child_images_dir.clone();
            let mut allowed_roots = Vec::new();
            if let Some(parent_dir) = parent_session_path.parent() {
                if !parent_dir.as_os_str().is_empty() {
                    allowed_roots.push(parent_dir.to_path_buf());
                }
            }
            allowed_roots.push(self.sessions_dir.clone());
            allowed_roots.push(config.cwd.clone());
            if req.parent_config.cwd != config.cwd {
                allowed_roots.push(req.parent_config.cwd.clone());
            }
            allowed_roots.extend(config.policy.writable_roots.iter().cloned());
            let (updated_items, returned_guard) = tokio::task::spawn_blocking(move || {
                copy_inherited_images_nofollow_with_roots(
                    &mut initial_items,
                    &parent_session_path,
                    &allowed_roots,
                    &child_images_dir_for_copy,
                )?;
                Ok::<_, SubagentError>((initial_items, files_guard))
            })
            .await
            .map_err(|err| {
                SubagentError::Runtime(format!("inherited image copy task failed: {err}"))
            })??;
            initial_items = updated_items;
            files_guard = returned_guard;
        }
        let _ = preflight_child_request(
            &initial_items,
            req.fork_turns,
            &route,
            thinking_level,
            &tool_defs,
            &req.agent_path,
            &child_session_id,
            &req.parent_session_id,
            &req.parent_path,
            &req.initial_task,
        )?;

        let (inherited_cache, pending_task_cache_key) = match req.fork_turns {
            ForkTurns::All => (
                req.parent_cache_lineage
                    .for_history_fork(Some(&req.parent_session_id)),
                None,
            ),
            ForkTurns::None => (
                chat::CacheLineage::default(),
                req.parent_cache_seed
                    .filter(|s| !s.trim().is_empty())
                    .map(|seed| chat::PendingTaskCacheKey::new(format!("{seed}:{}", role.name))),
            ),
        };
        let persisted_config = config.clone();
        config.initial_items = Some(initial_items);

        let caller_taint = req
            .caller_taint
            .or_else(|| Some(Arc::new(CallerTaintSession::new(child_session_id.clone()))));
        let handle = self
            .start(
                &mut config,
                child_session_path,
                ChildChatStartup::Create {
                    inherited: inherited_cache,
                    candidate: pending_task_cache_key.clone(),
                },
                child_session_id,
                req.agent_path,
                req.root_session_id,
                req.parent_session_id,
                req.parent_origins,
                &req.role_catalog,
                req.shared_role_catalog,
                req.live_root_policy,
                caller_taint,
                req.inbox_drainer,
                req.waiting_counter,
                req.waiting_notifier,
                req.child_control_slot,
                Some(overrides),
                inherited_reads,
                fork_identities,
            )
            .await
            .map_err(|err| match err {
                HostError::Io(e) => SubagentError::Persistence(format!(
                    "cannot start child session {}: {e}",
                    artifacts.session_path.display()
                )),
                HostError::Chat(e) => SubagentError::Persistence(format!(
                    "cannot start child session {}: {e}",
                    artifacts.session_path.display()
                )),
                other => SubagentError::Runtime(other.to_string()),
            })?;
        {
            *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
        }
        // Handle is now stored in `slot` (or owned by caller's PendingSpawnGuard if `staged_slot` is set).
        files_guard.disarm();

        self.pause_before_return().await;
        self.maybe_shutdown_child_before_return(&slot).await?;

        Ok(SpawnedChild {
            pending_task_cache_key,
            config: persisted_config,
            artifacts,
        })
    }

    pub async fn reload(&self, mut req: ReloadRequest) -> Result<SessionHandle, SubagentError> {
        if let Some(ref live_root) = req.live_root_policy {
            let tightened = tighten_session_policy(
                &req.config.policy,
                &live_root
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            req.config.policy = tightened.clone();
            req.config.reload_spec.policy = PersistedSessionPolicy::from_policy(&tightened);
        }
        let caller_taint = req
            .caller_taint
            .or_else(|| Some(Arc::new(CallerTaintSession::new(req.session_id.clone()))));
        let reload_path = req.session_path.clone();
        self.enforce_host_constraints(&mut req.config);
        self.start(
            &mut req.config,
            req.session_path,
            ChildChatStartup::Reload {
                retained: req.pending_task_cache_key,
            },
            req.session_id,
            req.agent_path,
            req.root_session_id,
            req.parent_session_id,
            req.origins,
            &req.role_catalog,
            req.shared_role_catalog,
            req.live_root_policy,
            caller_taint,
            req.inbox_drainer,
            req.waiting_counter,
            req.waiting_notifier,
            req.child_control_slot,
            None,
            Default::default(),
            Default::default(),
        )
        .await
        .map_err(|err| match err {
            HostError::Resume(reason) if reason.starts_with("missing_fork_surface:") => {
                SubagentError::NotResumable(
                    super::config::ReloadConfigError::MissingForkSurface
                        .as_str()
                        .into(),
                )
            }
            HostError::Io(e) => SubagentError::Persistence(format!(
                "cannot reload child session {}: {e}",
                reload_path.display()
            )),
            HostError::Chat(e) => SubagentError::Persistence(format!(
                "cannot reload child session {}: {e}",
                reload_path.display()
            )),
            other => SubagentError::Runtime(other.to_string()),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    fn record_create(&self) {
        self.hooks.create_count.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn record_create(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    fn take_injected_failure(&self) -> bool {
        loop {
            let current = self.hooks.fail_remaining.load(Ordering::SeqCst);
            if current == 0 {
                return false;
            }
            if self
                .hooks
                .fail_remaining
                .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn take_injected_failure(&self) -> bool {
        false
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn pause_before_return(&self) {
        let gate = self
            .hooks
            .return_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(gate) = gate else {
            return;
        };
        if gate.pause_at != SpawnPause::BeforeFactoryReturn {
            return;
        }
        let release = gate.release.notified();
        tokio::pin!(release);
        release.as_mut().enable();
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        release.await;
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn pause_before_return(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    async fn maybe_shutdown_child_before_return(
        &self,
        slot: &Arc<Mutex<Option<SessionHandle>>>,
    ) -> Result<(), SubagentError> {
        if self.hooks.shutdown_before_return.load(Ordering::SeqCst) {
            let handle = slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            let parked = ReturnToSlot {
                slot: Arc::clone(slot),
                handle,
            };
            if let Some(handle) = parked.handle.as_ref() {
                handle.shutdown().await.map_err(SubagentError::Runtime)?;
            }
            drop(parked);
        }
        Ok(())
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn maybe_shutdown_child_before_return(
        &self,
        _slot: &Arc<Mutex<Option<SessionHandle>>>,
    ) -> Result<(), SubagentError> {
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        config: &mut ChildSessionConfig,
        session_path: PathBuf,
        startup: ChildChatStartup,
        child_session_id: String,
        agent_path: String,
        root_session_id: String,
        parent_session_id: String,
        origins: SubagentOrigins,
        role_catalog: &RoleCatalog,
        shared_role_catalog: Option<Arc<std::sync::RwLock<RoleCatalog>>>,
        live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
        caller_taint: Option<Arc<CallerTaintSession>>,
        inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
        waiting_counter: Option<Arc<AtomicUsize>>,
        waiting_notifier: Option<WaitingNotifier>,
        child_control_slot: Option<Arc<dyn AgentControl>>,
        precomputed_overrides: Option<Option<ChildBridgeOverrides>>,
        inherited_reads: tools::FileReadSnapshot,
        fork_identities: chat::ForkToolHistory,
    ) -> Result<SessionHandle, HostError> {
        let remote = self.inherited.as_ref().is_some_and(|inherited| {
            !matches!(inherited.workspace.namespace(), "native" | "local")
        });
        config.policy.policy = config
            .policy
            .policy
            .clone()
            .with_workspace_path_mode(remote);
        let resident = self
            .resident_budget
            .as_ref()
            .map(|b| b.try_reserve(1, 0))
            .transpose()
            .map_err(|_| HostError::Resume("resident session limit".into()))?;
        let endpoint = &config.route.endpoint;
        let provider_scope = sampler::derive_provider_scope(
            endpoint.api_backend,
            None,
            config.route.model_id.clone(),
            &endpoint.base_url,
        )
        .map_err(|err| HostError::Resume(err.to_string()))?;
        if let Some(check) = &self.turn_admission {
            let mut admission_scope = provider_scope.clone();
            if !config.route.route_name.is_empty() {
                admission_scope.provider_id = config.route.route_name.clone();
            }
            check(&admission_scope).map_err(HostError::Resume)?;
        }
        let base_correlation = AgentEventCorrelation {
            root_session_id: root_session_id.clone(),
            parent_session_id: Some(parent_session_id.clone()),
            session_id: child_session_id.clone(),
            agent_path: agent_path.clone(),
            turn_id: None,
            tool_call_id: None,
        };
        let parent_delivery = self.delivery.policy()?;
        let delivery = match &parent_delivery {
            crate::EventDeliveryPolicy::ReliablePrepared(budget, admission) => {
                if self
                    .inherited
                    .as_ref()
                    .and_then(|i| i.budget.as_ref())
                    .is_some_and(|inherited| !Arc::ptr_eq(inherited, budget))
                {
                    return Err(HostError::Resume("child processing budget mismatch".into()));
                }
                let native = session_path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| HostError::Resume("invalid child native identity".into()))?;
                let completion = crate::ChildCompletionAdmission::new_with_correlation(
                    admission.clone(),
                    &child_session_id,
                    native,
                    base_correlation.clone(),
                )
                .map_err(|error| HostError::Resume(error.to_string()))?;
                crate::EventDeliveryPolicy::ReliableCompletion(budget.clone(), completion)
            }
            crate::EventDeliveryPolicy::ReliableCompletion(budget, parent) => {
                let native = session_path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| HostError::Resume("invalid child native identity".into()))?;
                let child = crate::ChildCompletionAdmission::nested_with_correlation(
                    parent.clone(),
                    &child_session_id,
                    native,
                    base_correlation.clone(),
                )
                .map_err(|error| HostError::Resume(error.to_string()))?;
                crate::EventDeliveryPolicy::ReliableCompletion(budget.clone(), child)
            }
            _ => parent_delivery.clone(),
        };

        let mut child_permission = ChildPermissionHandle::new(
            Arc::clone(&self.permission),
            agent_path.clone(),
            child_session_id.clone(),
            waiting_counter,
        );
        if let Some(notifier) = waiting_notifier {
            let sid = child_session_id.clone();
            child_permission =
                child_permission.with_waiting_notifier(Arc::new(move || notifier(&sid)));
        }
        let permission = Arc::new(child_permission) as Arc<dyn PermissionHandle>;

        let explicit_discovery = self.inherited.as_ref().is_some_and(|inherited| {
            crate::discovery_backend::uses_explicit_discovery(
                inherited.backends.discovery_files.as_ref(),
            )
        });
        if precomputed_overrides.is_none() {
            prepare_child_discovery(config, self.inherited.as_ref()).await?;
        }
        let skill_config = config.skills.clone();
        let skill_roots = config.discovery_roots.clone();
        let authorized_skills = if explicit_discovery {
            let inherited = self.inherited.as_ref().expect("explicit discovery");
            let cancel = CancellationToken::new();
            Some(
                crate::discovery_backend::discover_authorized(
                    Arc::clone(&inherited.backends.discovery_files),
                    &skill_roots,
                    &skill_config,
                    cancel,
                )
                .await
                .map_err(HostError::Resume)?,
            )
        } else {
            None
        };

        let loaded = load_child_chat(
            config,
            session_path,
            FileOpLock::new(),
            startup,
            &agent_path,
            role_catalog,
            child_control_slot,
            self.inherited.clone(),
            self.allows_subagent_grade_for(&config.routes),
            precomputed_overrides,
            fork_identities,
        )
        .await?;

        loaded.bridge.file_reads().replace(inherited_reads);
        let sampler = self.spawn_child_sampler(config)?;
        let handle = finish_child_session(
            config.clone(),
            loaded,
            sampler,
            permission,
            provider_scope,
            ChildSessionWiring {
                root_cache_switch: self.root_cache_switch.clone(),
                origins,
                changes: self.changes.clone(),
                inbox_drainer,
                live_root_policy,
                caller_taint,
                event_correlation: Some(base_correlation),
                task_log_limit_bytes: self.task_log_limit_bytes,
                session_log_limit_bytes: self.session_log_limit_bytes,
                delivery,
                inherited: self.inherited.clone(),
                tandrio_home: self.tandrio_home.clone(),
                protected_skill_roots: self.protected_skill_roots.clone(),
                sampling_access: self.sampling_access.clone(),
                aux_sampling_access: self.aux_sampling_access.clone(),
                disabled_providers: self.disabled_providers.clone(),
                small_model: self.small_model.get(),
                aux_llm_client: self.aux_llm_client.clone(),
                role_catalog: shared_role_catalog
                    .unwrap_or_else(|| Arc::new(std::sync::RwLock::new(role_catalog.clone()))),
                workspace_trust_source: self.workspace_trust_source.clone(),
            },
        );
        *handle
            .hub()
            .turn_admission
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.turn_admission.clone();
        if let Some(providers) = &self.disabled_providers {
            handle.hub().set_disabled_providers(providers.clone());
        }
        if let Some(resident) = resident {
            handle.hold_residency(resident);
        }
        if let Some(catalog) = authorized_skills {
            handle
                .extensions()
                .configure_skills(skill_config, skill_roots, Arc::new(catalog));
            if let Some(bridge) = handle.tool_bridge() {
                handle.extensions().publish_skills(&bridge);
            }
        }
        self.notify_created(&handle);
        Ok(handle)
    }

    fn spawn_child_sampler(&self, config: &ChildSessionConfig) -> Result<SamplerHandle, HostError> {
        match self
            .hooks
            .sampler_factory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            Some(factory) => Ok(factory(config)),
            None => {
                let mut built = crate::session::sampler_config_from_route(
                    &config.route,
                    config.auto_compact_threshold_percent,
                )
                .map_err(HostError::Resume)?;
                built.command_cwd.get_or_insert_with(|| config.cwd.clone());
                if self.sampling_access.is_some() && !config.route.route_name.is_empty() {
                    built.provider_scope = protocol::ProviderScope::new(
                        built.api_backend,
                        config.route.route_name.clone(),
                        config.route.model_id.clone(),
                    );
                }
                match &self.sampling_access {
                    Some(access) => Ok(SamplerHandle::spawn_with_access(built, access.clone())),
                    None => Ok(SamplerHandle::spawn(built)),
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn notify_created(&self, handle: &SessionHandle) {
        if let Some(hook) = self
            .hooks
            .on_created
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            hook(handle);
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn notify_created(&self, _handle: &SessionHandle) {}
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use agent::{PromptProfile, RoleCatalog};
    use async_trait::async_trait;
    use protocol::{
        AgentMessageItem, AgentMessageKind, ApiBackend, AuthScheme, ConversationItem,
        ConversationResponse, ImageRef, ThinkingLevel, ToolCall, UserItem,
    };
    use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedResponse};
    use skills::{DiscoveryRoots, SkillsConfig};
    use tokio::sync::{oneshot, Notify};
    use tools::{
        BashEnforcement, ForkTurns, PermissionDecision, PermissionGrant, PermissionHandle,
        PermissionPolicy, PermissionPreview, PermissionRule, RuleAction, RuleTool, SessionPolicy,
        SubagentError, ToolScope, WaitBounds, AGENT_COORDINATION_TOOLS,
    };

    use super::*;
    use crate::session::{AgentInboxDrainer, NextAgentTurn, RouteSnapshot, TurnOutcome};
    use crate::subagents::config::{
        default_child_role, ConfigRef, ConfigSourceRef, PersistedAgentDefinition,
        PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy,
        DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };
    use crate::subagents::fork::preview_child_agent_surface;

    struct RecordingPermission {
        last_preview: Mutex<Option<PermissionPreview>>,
        gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
        bypass: AtomicBool,
    }

    impl RecordingPermission {
        fn new() -> Self {
            Self {
                last_preview: Mutex::new(None),
                gate: Mutex::new(None),
                bypass: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl PermissionHandle for RecordingPermission {
        async fn request(
            &self,
            name: &str,
            summary: &str,
            grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.request_preview(name, &PermissionPreview::new("", summary), grant)
                .await
        }

        async fn request_preview(
            &self,
            _name: &str,
            preview: &PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            *self.last_preview.lock().unwrap() = Some(preview.clone());
            let gate = self.gate.lock().unwrap().clone();
            if let Some((entered, release)) = gate {
                let release_fut = release.notified();
                tokio::pin!(release_fut);
                release_fut.as_mut().enable();
                entered.notify_one();
                release_fut.await;
            }
            PermissionDecision::Allow
        }

        fn set_bypass(&self, on: bool) {
            self.bypass.store(on, Ordering::SeqCst);
        }

        fn bypass(&self) -> bool {
            self.bypass.load(Ordering::SeqCst)
        }

        fn set_accept_edits(&self, _on: bool) {}
        fn accept_edits(&self) -> bool {
            false
        }
        fn grant(&self, _grant: PermissionGrant) {}
        fn is_granted(&self, _grant: &PermissionGrant) -> bool {
            false
        }
    }

    struct TestDrainer {
        drained_turns: Mutex<Vec<String>>,
        submitted_ids: Mutex<Vec<String>>,
        finished_tx: Mutex<Option<oneshot::Sender<TurnOutcome>>>,
    }

    impl TestDrainer {
        fn new() -> (Self, oneshot::Receiver<TurnOutcome>) {
            let (tx, rx) = oneshot::channel();
            (
                Self {
                    drained_turns: Mutex::new(Vec::new()),
                    submitted_ids: Mutex::new(Vec::new()),
                    finished_tx: Mutex::new(Some(tx)),
                },
                rx,
            )
        }
    }

    #[async_trait]
    impl AgentInboxDrainer for TestDrainer {
        async fn drain_ready(
            &self,
            _for_running_turn: bool,
            _close_if_empty: bool,
            turn_id: &str,
        ) -> Result<usize, String> {
            self.drained_turns.lock().unwrap().push(turn_id.to_string());
            Ok(0)
        }

        fn on_sampling_submitted(&self, message_ids: &[String]) {
            self.submitted_ids
                .lock()
                .unwrap()
                .extend(message_ids.iter().cloned());
        }

        fn on_turn_finished_and_claim_next(
            &self,
            _finished_turn_id: &str,
            outcome: &TurnOutcome,
            _allow_chain: bool,
            _drop_followups: bool,
        ) -> Option<NextAgentTurn> {
            if let Some(tx) = self.finished_tx.lock().unwrap().take() {
                let _ = tx.send(outcome.clone());
            }
            None
        }
    }

    fn test_route(model_id: &str, context_window: u64) -> RouteSnapshot {
        RouteSnapshot {
            route_name: "openai".to_string(),
            model_id: model_id.to_string(),
            endpoint: EndpointUpdate {
                base_url: "https://test.example/v1".to_string(),
                api_key: None,
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: AuthScheme::None,
                headers: Vec::new(),
                header_values: Default::default(),
                command_cwd: None,
                query_params: Vec::new(),
                model: model_id.to_string(),
                context_window,
                max_completion_tokens: 1024,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: false,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: false,
                accepts_images: true,
            },
            parallel_tool_calls: None,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        }
    }

    fn parent_config(cwd: &Path, route: RouteSnapshot) -> ChildSessionConfig {
        let prompt_profile = PromptProfile::default();
        let policy = SessionPolicy::default();
        let role = default_child_role();
        let reload_spec = PersistedChildConfig {
            version: super::super::store::AGENT_RECORD_VERSION,
            cwd: cwd.to_path_buf(),
            definition: PersistedAgentDefinition::from_prompt_profile(&prompt_profile),
            policy: PersistedSessionPolicy::from_policy(&policy),
            skills: SkillsConfig::default(),
            discovery_roots: DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 100,
            route: PersistedRouteSettings::from_route(&route, None),
            provider: ConfigRef {
                source: ConfigSourceRef::Ephemeral,
                selector: route.model_id.clone(),
                revision: "rev-1".to_string(),
            },
            mcp: BTreeMap::new(),
            credential_refs: Vec::new(),
            role_name: role.name.clone(),
            role_instructions: role.instructions.clone(),
            effective_tool_scope: ToolScope::All,
            tools_config: tools::ToolsConfig::default(),
            can_delegate: true,
            can_background_bash: true,
            fork_turns: ForkTurns::All,
            output: None,
            fork_surface_path: None,
            wait_bounds: WaitBounds::default(),
            max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
        };
        ChildSessionConfig {
            cwd: cwd.to_path_buf(),
            prompt_profile,
            route: route.clone(),
            routes: vec![route],
            thinking_level: None,
            policy,
            mcp_servers: BTreeMap::new(),
            skills: SkillsConfig::default(),
            discovery_roots: DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 100,
            role,
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec,
        }
    }

    fn child_for_surface(dir: &Path, surface: ForkRequestSurface) -> Arc<tools::ToolBridge> {
        let mut config = parent_config(dir, test_route("model", 256000));
        config.reload_spec.tools_config =
            tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]);
        config.fork_surface = Some(surface);
        super::super::fork::build_child_tool_bridge_and_prompt_with(
            &config,
            FileOpLock::new(),
            "/root/a",
            &RoleCatalog::builtin(),
            None,
            false,
            None,
        )
        .1
    }

    // Reseal after editing so the test reaches declaration validation instead
    // of failing at the outer table checksum.
    fn edit_origin(surface: &mut ForkRequestSurface, name: &str, field: &str, value: &str) {
        let mut table = serde_json::to_value(surface.origins.as_ref().unwrap()).unwrap();
        let entry = table["entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|e| e["name"] == name)
            .unwrap();
        entry[field] = value.into();
        surface.origins = Some(serde_json::from_value(table).unwrap());
        surface.origins.as_mut().unwrap().bind("nested", 3, "host");
    }

    #[tokio::test]
    async fn bg_p1_guidance_fork_and_restricted_child() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = parent_config(dir.path(), test_route("model", 256000));
        let summary = build_fork_restrictions_summary(&config).unwrap();
        assert!(summary.contains("Service handoff is unavailable"));
        assert!(!summary.contains("a subagent may start the service"));
        config.service_handoff = true;
        let summary = build_fork_restrictions_summary(&config).unwrap();
        assert!(summary.contains("Only the host can authorize a registered service"));
        assert!(summary.contains("Host commit transfers ownership"));
        assert!(summary.contains("The receipt only confirms it"));
        assert!(summary.contains("fresh request after transfer"));
        assert!(summary.contains("you may start a background service"));
        assert!(summary.contains("overrides inherited background and service instructions"));
        assert!(summary.contains("read-only access by qualified ID"));
        assert!(summary.contains("only task_id"));
        assert!(summary.contains("check terminal status and exit code"));
        assert!(!summary.contains("Only interactive roots"));
        assert!(!summary.contains("You must diagnose, stop and verify your own tasks."));
        config.reload_spec.can_background_bash = false;
        let restricted = build_fork_restrictions_summary(&config).unwrap();
        assert!(restricted.contains("foreground only"));
        assert!(!restricted.contains("you may start a background service"));
    }

    #[tokio::test]
    async fn bg_p1_frozen_policy_after_compaction_uses_live_host() {
        use super::super::fork::{stable_prefix_len, verified_boundary};
        let dir = tempfile::tempdir().unwrap();
        let mut config = parent_config(dir.path(), test_route("model", 256000));
        let mut surface: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let snapshot = tools::ToolBridge::mvp().snapshot();
        surface.tool_specs = snapshot.definitions();
        surface.capture_origins(&snapshot, None);
        let previous = "Only interactive roots should start long-lived services. Subagents must run work with a definite end.";
        surface.effective_system_prompt = previous.into();
        let original = agent::render_fork_boundary_message_with_restrictions(
            "/root/child",
            "child",
            &config.role.name,
            "keep service",
            Some(previous),
        );
        let mut history = vec![
            ConversationItem::system(previous),
            ConversationItem::user("context"),
        ];
        surface
            .origins
            .as_mut()
            .unwrap()
            .bind("child", stable_prefix_len(&history), &original);
        history.push(ConversationItem::system_reminder(original.clone()));
        config.fork_surface = Some(surface);
        for enabled in [true, false] {
            config.service_handoff = enabled;
            let (raw, projected) =
                verified_boundary(&config, "/root/child", "child", &history).unwrap();
            assert_eq!(raw, original);
            assert!(projected.contains("keep service"));
            assert!(projected.contains("overrides inherited background and service instructions"));
            assert!(!projected.contains(previous));
            assert_eq!(
                projected.contains("you may start a background service"),
                enabled
            );
            assert_eq!(
                projected.contains("Service handoff is unavailable"),
                !enabled
            );
            assert_eq!(
                config
                    .fork_surface
                    .as_ref()
                    .unwrap()
                    .effective_system_prompt,
                previous
            );
        }
    }

    #[tokio::test]
    async fn bg_p0_tool_contract_full_fork() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        struct Counter(AtomicUsize, tools::BackendShell);
        #[async_trait::async_trait]
        impl tools::CommandBackend for Counter {
            fn shell_capability(&self) -> tools::BackendShell {
                self.1.clone()
            }

            async fn spawn(
                &self,
                _: tools::CommandSpec,
                _: tokio_util::sync::CancellationToken,
            ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(tools::BackendError::io("unexpected spawn"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = parent_config(dir.path(), test_route("model", 256000));
        let mut surface: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let old: Vec<protocol::ToolSpec> =
            serde_json::from_str(include_str!("../../../tools/src/tasks-4620d303.json")).unwrap();
        for spec in &mut surface.tool_specs {
            if let Some(previous) = old.iter().find(|s| s.name == spec.name) {
                *spec = previous.clone();
            }
        }
        config.fork_surface = Some(surface.clone());
        let build = |backend: Arc<Counter>| {
            super::super::fork::build_child_tool_bridge_and_prompt_with(
                &config,
                FileOpLock::new(),
                "/root/a",
                &RoleCatalog::builtin(),
                None,
                false,
                Some(super::super::fork::ChildBridgeOverrides {
                    commands: Some(backend),
                    files: None,
                    native_shell_files: None,
                    remote_workspace: false,
                    agents_text: None,
                    agents_ranges: None,
                    agent_paths: None,
                    interaction: None,
                }),
            )
        };
        // This saved declaration is for native Bash. An unspecified shell
        // must not inherit its background capability.
        let unknown = Arc::new(Counter(AtomicUsize::new(0), tools::BackendShell::Unknown));
        assert!(!build(unknown.clone()).1.can_background_bash());
        assert_eq!(unknown.0.load(Ordering::SeqCst), 0);
        let backend = Arc::new(Counter(
            AtomicUsize::new(0),
            tools::BackendShell::Bash {
                program: "/bin/bash".into(),
            },
        ));
        let (_, bridge) = build(backend.clone());
        assert!(bridge.can_background_bash());
        for value in [true, false] {
            let ctx = tools::ToolContext::new(
                dir.path().into(),
                tokio_util::sync::CancellationToken::new(),
            );
            assert!(
                !bridge
                    .call(
                        ctx,
                        "bash",
                        serde_json::json!({"command":"true","block_until_ms":0,"detach":value}),
                        "fork"
                    )
                    .await
                    .ok
            );
        }
        assert_eq!(backend.0.load(Ordering::SeqCst), 0);
        let mut effective = surface.clone();
        effective.migrate(&bridge.snapshot(), true);
        assert!(effective
            .tool_specs
            .iter()
            .map(|s| &s.name)
            .eq(surface.tool_specs.iter().map(|s| &s.name)));
        for spec in &old {
            assert!(effective
                .tool_specs
                .contains(&bridge.snapshot().get(&spec.name).unwrap().tool.definition()));
            assert!(surface.tool_specs.contains(spec));
        }
    }

    #[tokio::test]
    async fn bg_contract_fork_origin_external_namesake() {
        let dir = tempfile::tempdir().unwrap();
        let mut surface: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let before = surface
            .tool_specs
            .iter()
            .find(|s| s.name == "bash")
            .unwrap()
            .clone();
        let snapshot = tools::ToolBridge::mvp().snapshot();
        surface.capture_origins(&snapshot, None);
        for name in ["kill_task", "get_task_output"] {
            let mut namesake = surface.clone();
            let before = namesake
                .tool_specs
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .clone();
            edit_origin(&mut namesake, name, "origin", "mcp");
            namesake.migrate(&snapshot, true);
            assert!(namesake.tool_specs.contains(&before));
            assert!(!child_for_surface(dir.path(), namesake).can_background_bash());
        }
        // Even byte-identical legacy Bash must not override explicit external provenance.
        edit_origin(&mut surface, "bash", "origin", "mcp");
        assert!(!surface.valid_origins("nested"), "unqualified MCP name");
        surface.migrate(&snapshot, true);
        assert_eq!(
            surface.tool_specs.iter().find(|s| s.name == "bash"),
            Some(&before)
        );
        let bridge = child_for_surface(dir.path(), surface);
        assert!(!bridge.can_background_bash());
        let result = bridge
            .call(
                tools::ToolContext::new(
                    dir.path().into(),
                    tokio_util::sync::CancellationToken::new(),
                ),
                "bash",
                serde_json::json!({"command":"true","block_until_ms":0}),
                "external",
            )
            .await;
        assert!(!result.ok && bridge.tasks.record_snapshots().is_empty());
    }

    #[tokio::test]
    async fn bg_contract_fork_origin_deferred_digest() {
        let dir = tempfile::tempdir().unwrap();
        let mut surface: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let parent = tools::ToolBridge::mvp().with_tools_config(
            tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]),
        );
        let source = parent.snapshot();
        surface.tool_specs = source.definitions();
        surface.capture_origins(&source, None);
        surface.origins.as_mut().unwrap().bind("nested", 3, "host");
        assert!(surface.valid_origins("nested"));
        let args =
            serde_json::json!({"name":"bash","arguments":{"command":"true","block_until_ms":0}});
        for changed in [
            None,
            Some("bash"),
            Some("get_task_output"),
            Some("kill_task"),
        ] {
            let mut inherited = surface.clone();
            if let Some(name) = changed {
                edit_origin(&mut inherited, name, "digest", &"a".repeat(64));
            }
            assert!(inherited.valid_origins("nested"));
            if changed.is_some() {
                let mut config = parent_config(dir.path(), test_route("model", 256000));
                config.fork_surface = Some(inherited.clone());
                config.reload_spec.tools_config = source.tools_config().clone();
                let result = load_child_chat(
                    &mut config,
                    dir.path().join("nested.jsonl"),
                    FileOpLock::new(),
                    ChildChatStartup::Reload { retained: None },
                    "/root/a",
                    &RoleCatalog::builtin(),
                    None,
                    None,
                    false,
                    None,
                    Default::default(),
                )
                .await;
                assert!(matches!(result,Err(HostError::Resume(message))
                    if message.contains("missing_fork_surface: inherited deferred task declaration mismatch")));
            }
            let bridge = child_for_surface(dir.path(), inherited);
            let snapshot = bridge.snapshot();
            let ctx = tools::ToolContext::new(
                dir.path().into(),
                tokio_util::sync::CancellationToken::new(),
            )
            .with_tool_snapshot(snapshot.clone());
            let search = bridge
                .call(
                    ctx.clone(),
                    "tool_search",
                    serde_json::json!({"query":"select:bash"}),
                    "review",
                )
                .await;
            assert_eq!(
                search.prompt_text.contains("block_until_ms"),
                changed.is_none(),
                "{changed:?}"
            );
            let resolved =
                tools::resolve_deferred_tool_call(&snapshot, bridge.reviewed_declarations(), &args);
            let started = match resolved {
                Ok(call) => {
                    call.registered
                        .tool
                        .call(ctx.with_call_id("deferred"), call.arguments)
                        .await
                        .ok
                }
                Err(_) => false,
            };
            assert_eq!(started, changed.is_none(), "{changed:?}");
            assert_eq!(
                bridge.tasks.record_snapshots().len(),
                usize::from(changed.is_none())
            );
            bridge.kill_all_background().await;
        }
        let mut malformed = surface.clone();
        edit_origin(&mut malformed, "bash", "digest", &"z".repeat(64));
        assert!(!malformed.valid_origins("nested"));
        // Replacing only the wake description leaves the ordinary schema
        // review fingerprint unchanged. The verified child expansion must hold.
        let child = Arc::try_unwrap(child_for_surface(dir.path(), surface))
            .ok()
            .unwrap();
        let replaced = child.with_background_policy(parent.background_policy());
        replaced
            .reviewed_declarations()
            .record(&source.get("bash").unwrap());
        assert!(tools::resolve_deferred_tool_call(
            &replaced.snapshot(),
            replaced.reviewed_declarations(),
            &args
        )
        .is_err());
    }

    #[test]
    fn bg_contract_fork_origin_reload_after_direct_layout_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::subagents::SubagentStore::open(dir.path().join("root.jsonl")).unwrap();
        let snapshot = tools::ToolBridge::mvp()
            .with_tools_config(
                tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]),
            )
            .snapshot();
        let mut parent: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        parent.tool_specs = snapshot.definitions();
        parent.capture_origins(&snapshot, None);
        let original_count = parent.tool_specs.len();
        assert!(parent.permits_background(snapshot.tools_config(), snapshot.scope()));

        // Even at the same position a changed bridge cannot vouch for hidden tools.
        let mut changed = parent.clone();
        changed
            .tool_specs
            .iter_mut()
            .find(|spec| spec.name == "tool_call")
            .unwrap()
            .description
            .push('!');
        for inherited in [None, Some(&parent)] {
            changed.capture_origins(&snapshot, inherited);
            assert!(!changed.permits_background(snapshot.tools_config(), snapshot.scope()));
        }

        // Grow and shrink the direct prefix, then promote a deferred namesake.
        // A declaration newly visible at a direct position has no direct evidence.
        for (extra, allowed) in [
            (Some("read_file"), true),
            (None, true),
            (Some("bash"), false),
            (Some("bash"), false),
            (None, false),
        ] {
            let mut next = parent.clone();
            next.tool_specs.truncate(original_count);
            if let Some(name) = extra {
                next.tool_specs
                    .push(snapshot.get(name).unwrap().tool.definition());
            }
            next.capture_origins(&snapshot, Some(&parent));
            let id = uuid::Uuid::now_v7().to_string();
            next.origins.as_mut().unwrap().bind(&id, 3, "host");
            store.write_fork_surface(&id, &next).unwrap();
            parent = store.read_fork_surface(&id).unwrap();
            assert_eq!(parent, next);
            assert_eq!(
                parent.permits_background(snapshot.tools_config(), snapshot.scope()),
                allowed,
                "{extra:?}"
            );
            if extra == Some("bash") {
                let table = serde_json::to_value(parent.origins.as_ref().unwrap()).unwrap();
                assert_eq!(table["entries"][original_count]["origin"], "unknown");
            }
        }
    }

    #[tokio::test]
    async fn bg_contract_fork_origin_rederive_and_reject() {
        use crate::subagents::fork::{build_child_tool_bridge_and_prompt_with, verified_boundary};
        let dir = tempfile::tempdir().unwrap();
        let mut config = parent_config(dir.path(), test_route("model", 256000));
        let mut surface: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let bash = surface
            .tool_specs
            .iter()
            .position(|spec| spec.name == "bash")
            .unwrap();
        let mut mcp = surface.tool_specs[bash].clone();
        mcp.name = "server__bash".into();
        surface.tool_specs.push(mcp.clone());
        for change in ["description", "parameters", "permission", "ok"] {
            let mut original = surface.clone();
            match change {
                "description" => original.tool_specs[bash].description.push('!'),
                "parameters" => original.tool_specs[bash].parameters["extra"] = true.into(),
                _ => {}
            }
            config.can_background_bash = change != "permission";
            config.fork_surface = Some(original.clone());
            let (_, bridge) = build_child_tool_bridge_and_prompt_with(
                &config,
                FileOpLock::new(),
                "/root/a",
                &RoleCatalog::builtin(),
                None,
                false,
                None,
            );
            assert_eq!(bridge.can_background_bash(), change == "ok");
            let snapshot = bridge.snapshot();
            let mut effective = original.clone();
            effective.migrate(&snapshot, bridge.can_background_bash());
            assert_eq!(effective.tool_specs.last(), Some(&mcp));
            if change != "ok" {
                if change == "permission" {
                    assert!(effective.tool_specs[bash].parameters["properties"]
                        .get("block_until_ms")
                        .is_none());
                } else {
                    assert_eq!(effective.tool_specs[bash], original.tool_specs[bash]);
                }
                let bash = snapshot.resolve_allowed("bash").unwrap();
                assert!(bash
                    .tool
                    .validate_preflight(&serde_json::json!({"command":"true","block_until_ms":0}))
                    .is_err());
            }
            let mut derived = effective.clone();
            derived.capture_origins(&snapshot, Some(&effective));
            derived.origins.as_mut().unwrap().bind("nested", 3, "host");
            assert!(derived.valid_origins("nested"));
            assert_eq!(
                derived.permits_background(snapshot.tools_config(), snapshot.scope()),
                change == "ok"
            );
        }

        let mut deferred = surface.clone();
        deferred.tool_specs.retain(|spec| spec.name != "bash");
        config.reload_spec.tools_config =
            tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]);
        for known_bridge in [true, false] {
            let mut inherited = deferred.clone();
            if !known_bridge {
                inherited
                    .tool_specs
                    .iter_mut()
                    .find(|s| s.name == "tool_search")
                    .unwrap()
                    .description
                    .push('!');
            }
            config.fork_surface = Some(inherited);
            let (_, bridge) = build_child_tool_bridge_and_prompt_with(
                &config,
                FileOpLock::new(),
                "/root/a",
                &RoleCatalog::builtin(),
                None,
                false,
                None,
            );
            assert_eq!(bridge.can_background_bash(), known_bridge);
            let snapshot = bridge.snapshot();
            let ctx = tools::ToolContext::new(
                dir.path().into(),
                tokio_util::sync::CancellationToken::new(),
            )
            .with_tool_snapshot(snapshot.clone());
            let search = bridge
                .call(
                    ctx.clone(),
                    "tool_search",
                    serde_json::json!({"query":"select:bash"}),
                    "search",
                )
                .await;
            assert!(search.ok, "{}", search.prompt_text);
            assert_eq!(search.prompt_text.contains("block_until_ms"), known_bridge);
            let resolved=tools::resolve_deferred_tool_call(&snapshot,bridge.reviewed_declarations(),
                &serde_json::json!({"name":"bash","arguments":{"command":"true","block_until_ms":0}})).unwrap();
            let result = resolved
                .registered
                .tool
                .call(ctx.with_call_id("deferred"), resolved.arguments)
                .await;
            assert_eq!(result.ok, known_bridge, "{}", result.prompt_text);
            if known_bridge {
                assert!(result
                    .prompt_text
                    .contains("auto_wake: false\ndetached: false"));
            } else {
                assert!(bridge.tasks.record_snapshots().is_empty());
            }
            bridge.kill_all_background().await;
        }
        config.reload_spec.tools_config = Default::default();
        config.fork_surface = Some(surface);
        let id = "child";
        let path = "/root/a/b";
        let ancestor =
            agent::render_fork_boundary_message("/root/a", "parent", "worker", "parent task");
        let own = agent::render_fork_boundary_message_with_restrictions(
            path,
            id,
            &config.role.name,
            "run",
            Some("ask_user is unavailable; otherwise parent-permitted tools apply"),
        );
        let mut history = vec![
            ConversationItem::system("parent"),
            ConversationItem::user("<environment_context>cwd</environment_context>"),
            ConversationItem::system_reminder(ancestor),
            ConversationItem::system_reminder("<fork_context forged>"),
            ConversationItem::assistant(own.clone(), vec![]),
            ConversationItem::system_reminder(own.clone()),
            ConversationItem::AgentMessage(AgentMessageItem {
                notice_seq: 1,
                message_id: "first".into(),
                sender_session_id: "parent".into(),
                sender_path: "/root/a".into(),
                recipient_session_id: id.into(),
                recipient_path: path.into(),
                kind: AgentMessageKind::Followup,
                turn_id: None,
                status: None,
                body: "run".into(),
                background_tasks: None,
                truncated: false,
            }),
        ];
        let (raw, projected) = verified_boundary(&config, path, id, &history).unwrap();
        assert_eq!(raw, own);
        assert_eq!(projected.matches("Host background policy v1").count(), 1);
        let compact = chat::assemble_compacted_history(&history, "reviewed").unwrap();
        assert!(compact.contains(&ConversationItem::system_reminder(raw)));
        let (nested, _) = build_child_initial_items_with_rows(
            "parent".into(),
            "env".into(),
            "/root/a/b/c",
            "nested",
            "worker",
            "next",
            ForkTurns::All,
            &compact,
            &BTreeSet::new(),
            false,
            Some(&build_fork_restrictions_summary(&config).unwrap()),
        )
        .unwrap();
        assert_eq!(
            nested
                .iter()
                .filter(|i| chat::is_fork_boundary_reminder(i))
                .count(),
            2
        );
        history.push(ConversationItem::system_reminder(own));
        assert!(verified_boundary(&config, path, id, &history).is_err());
        let session = dir.path().join("child.jsonl");
        let chat = chat::ChatStateHandle::spawn_forked(session.clone(), history)
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        let result = load_child_chat(
            &mut config,
            session,
            FileOpLock::new(),
            ChildChatStartup::Reload { retained: None },
            path,
            &RoleCatalog::builtin(),
            None,
            None,
            false,
            None,
            Default::default(),
        )
        .await;
        assert!(
            matches!(result,Err(HostError::Resume(reason)) if reason.contains("missing_fork_surface"))
        );
    }

    #[tokio::test]
    async fn factory_allocates_session_first_mounts_capabilities_permission_drainer_and_spawn_forked(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let sessions_dir = dir.path().join("subagents").join("root-1");
        let parent_jsonl = dir.path().join("root-1.jsonl");
        let parent_img_dir = chat::image_dir_for(&parent_jsonl);
        std::fs::create_dir_all(&parent_img_dir).unwrap();
        let img1 = parent_img_dir.join("img1.png");
        let tiny_png: [u8; 69] = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81,
            178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        std::fs::write(&img1, tiny_png).unwrap();

        let (sampler, probe) = scripted_handle(vec![ScriptedResponse::Events(vec![
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                    "child-done",
                    vec![],
                )]),
            },
        ])]);
        let sampler_slot = Arc::new(Mutex::new(Some(sampler)));
        let perm = Arc::new(RecordingPermission::new());
        let (drainer, finished_rx) = TestDrainer::new();
        let drainer = Arc::new(drainer);
        let waiting_counter = Arc::new(AtomicUsize::new(0));
        let live_root_policy = Arc::new(std::sync::RwLock::new(SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                tool: RuleTool::Bash,
                pattern: Some("rm*".to_string()),
                action: RuleAction::Deny,
            }])
            .unwrap(),
            writable_roots: vec![dir.path().to_path_buf()],
            enforce_workspace_boundary: false,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: true,
        }));

        let factory = ChildSessionFactory::new(perm.clone(), sessions_dir.clone())
            .with_sampler_factory(move |_cfg| sampler_slot.lock().unwrap().take().unwrap());

        let parent_items = vec![
            ConversationItem::system("PARENT-SYS"),
            ConversationItem::user("<environment_context>parent</environment_context>"),
            ConversationItem::User(UserItem {
                content: "check image".to_string(),
                images: vec![ImageRef::path(img1.to_string_lossy().into_owned())],
                prompt_index: Some(1),
                skill_invocation: None,
                created_at: None,
                interjection: false,
                client_message: None,
                user_authored_text: None,
            }),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c_open".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                }],
            ),
        ];

        // Use built-in `explorer` role (can_delegate = false, can_background_bash = false).
        let (handle, spawned) = factory
            .create(SpawnRequest {
                parent_cache_lineage: Default::default(),
                parent_cache_seed: None,
                parent_config: parent_config(dir.path(), test_route("gpt-5", 128_000)),
                parent_origins: SubagentOrigins::default(),
                parent_items,
                parent_is_mid_turn: true,
                parent_session_path: parent_jsonl,
                parent_session_id: "root-1".to_string(),
                parent_path: "/root".to_string(),
                root_session_id: "root-1".to_string(),
                agent_path: "/root/explore".to_string(),
                initial_task: "scan repository".to_string(),
                agent_type: Some("explorer".to_string()),
                fork_turns: ForkTurns::All,
                fork_surface: None,
                model: None,
                reasoning_effort: None,
                role_catalog: RoleCatalog::builtin(),
                shared_role_catalog: None,
                default_thinking_level: ThinkingLevel::Medium,
                live_root_policy: Some(Arc::clone(&live_root_policy)),
                caller_taint: None,
                inbox_drainer: Some(drainer.clone()),
                waiting_counter: Some(Arc::clone(&waiting_counter)),
                waiting_notifier: None,
                child_control_slot: None,
            })
            .await
            .unwrap();

        assert_eq!(handle.session_id(), spawned.artifacts.session_id);
        assert_eq!(handle.session_path(), spawned.artifacts.session_path);
        assert!(spawned.artifacts.session_path.exists());
        assert!(spawned.config.initial_items.is_none());

        // ToolBridge & capabilities exclude coordination tools and background bash tools.
        let tool_names: BTreeSet<String> = handle
            .tool_definitions()
            .into_iter()
            .map(|t| t.name)
            .collect();
        for name in AGENT_COORDINATION_TOOLS {
            assert!(!tool_names.contains(*name));
        }
        assert!(!tool_names.contains("bash"));
        assert!(!tool_names.contains("get_task_output"));
        assert!(!tool_names.contains("kill_task"));
        assert!(tool_names.contains("read_file"));

        // ChildPermissionHandle is mounted with agent_path, session_id, and waiting_counter.
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *perm.gate.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&release)));
        let perm_handle = handle.permission();
        let perm_task = tokio::spawn(async move {
            perm_handle
                .request_preview("read_file", &PermissionPreview::new("c1", "read"), None)
                .await
        });
        entered.notified().await;
        assert_eq!(waiting_counter.load(Ordering::SeqCst), 1);
        release.notify_one();
        assert_eq!(perm_task.await.unwrap(), PermissionDecision::Allow);
        assert_eq!(waiting_counter.load(Ordering::SeqCst), 0);
        let preview = perm.last_preview.lock().unwrap().clone().unwrap();
        assert_eq!(preview.source_agent_path.as_deref(), Some("/root/explore"));
        assert_eq!(
            preview.source_session_id.as_deref(),
            Some(spawned.artifacts.session_id.as_str())
        );

        // Raw JSONL persisted via spawn_forked does NOT yet contain synthetic "interrupted" tool result.
        let raw_items = handle.items().await.unwrap();
        assert!(!raw_items.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(tr) if tr.tool_call_id == "c_open"
        )));

        // Deliver initial Followup and trigger an AgentWake turn via drain_agent_inbox;
        // verify TurnCtx mounts inbox_drainer and build_request repairs unclosed call.
        handle
            .push_item(ConversationItem::AgentMessage(AgentMessageItem {
                notice_seq: 1,
                message_id: "msg-init".to_string(),
                sender_session_id: "root-1".to_string(),
                sender_path: "/root".to_string(),
                recipient_session_id: spawned.artifacts.session_id.clone(),
                recipient_path: "/root/explore".to_string(),
                kind: AgentMessageKind::Followup,
                turn_id: Some("turn-1".to_string()),
                status: None,
                body: "scan repository".to_string(),
                background_tasks: None,
                truncated: false,
            }))
            .await
            .unwrap();

        let _ = handle
            .drain_agent_inbox(
                true,
                Some("turn-1".to_string()),
                Some("msg-init".to_string()),
                None,
            )
            .await
            .unwrap();
        let outcome = finished_rx.await.unwrap();
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: "child-done".to_string(),
            }
        );

        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 1);
        let items = &requests[0].items;
        // `fork_turns = "all"` keeps parent's verbatim System prompt at [0] for prompt cache
        // and places role, agent_path, and restrictions inside `<fork_context>` at the boundary.
        match &items[0] {
            ConversationItem::System(sys) => {
                assert_eq!(sys.content, "PARENT-SYS");
            }
            other => panic!("expected System at [0], got {other:?}"),
        }
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r)
                if r.content.starts_with("<fork_context")
                    && r.content.contains(&spawned.artifacts.session_id)
                    && r.content.contains("/root/explore")
                    && r.content.contains("explorer")
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(tr) if tr.tool_call_id == "c_open" && tr.content == protocol::INTERRUPTED_TOOL_RESULT
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(m) if m.message_id == "msg-init"
        )));
        assert!(!drainer.drained_turns.lock().unwrap().is_empty());
        assert_eq!(
            drainer.submitted_ids.lock().unwrap().as_slice(),
            ["msg-init"]
        );

        // Reload with tightened live_root_policy and verify policy & preserved fork history.
        let child_path = handle.session_path();
        let child_id = handle.session_id();
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        let (sampler2, _) = scripted_handle(vec![]);
        let sampler2_slot = Arc::new(Mutex::new(Some(sampler2)));
        let reload_factory = ChildSessionFactory::new(perm.clone(), sessions_dir)
            .with_sampler_factory(move |_| sampler2_slot.lock().unwrap().take().unwrap());
        let stricter_live = Arc::new(std::sync::RwLock::new(SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                tool: RuleTool::Read,
                pattern: Some("*secret*".to_string()),
                action: RuleAction::Deny,
            }])
            .unwrap(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: BashEnforcement::RequireSandbox,
            sandbox_available: false,
        }));
        let reloaded = reload_factory
            .reload(ReloadRequest {
                pending_task_cache_key: None,
                config: spawned.config,
                origins: SubagentOrigins::default(),
                session_path: child_path,
                root_session_id: "root-1".to_string(),
                parent_session_id: "root-1".to_string(),
                session_id: child_id.clone(),
                agent_path: "/root/explore".to_string(),
                role_catalog: RoleCatalog::builtin(),
                shared_role_catalog: None,
                live_root_policy: Some(stricter_live),
                caller_taint: None,
                inbox_drainer: None,
                waiting_counter: None,
                waiting_notifier: None,
                child_control_slot: None,
            })
            .await
            .unwrap();
        assert_eq!(
            reloaded.policy().bash_enforcement,
            BashEnforcement::RequireSandbox
        );
        assert!(reloaded.policy().enforce_workspace_boundary);
        let reloaded_items = reloaded.items().await.unwrap();
        assert!(reloaded_items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.contains(&child_id)
        )));
        reloaded.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn factory_cleans_up_jsonl_and_images_on_preflight_failure_and_future_drop() {
        let dir = tempfile::tempdir().unwrap();
        let sessions_dir = dir.path().join("subagents").join("root-1");
        let parent_jsonl = dir.path().join("root-1.jsonl");
        let parent_img_dir = chat::image_dir_for(&parent_jsonl);
        std::fs::create_dir_all(&parent_img_dir).unwrap();
        let img1 = parent_img_dir.join("img1.png");
        std::fs::write(
            &img1,
            [
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0,
                1, 8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99,
                224, 81, 178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68,
                174, 66, 96, 130,
            ],
        )
        .unwrap();

        let perm = Arc::new(RecordingPermission::new());
        let factory = ChildSessionFactory::new(perm, sessions_dir.clone());
        let staged_slot = Arc::new(Mutex::new(None));
        let handle_slot = Arc::new(Mutex::new(None));

        // 1. Preflight failure (tiny context_window) must unlink BOTH <id>.jsonl and <id>.jsonl.images/.
        let err = factory
            .create_tracked(
                SpawnRequest {
                    parent_cache_lineage: Default::default(),
                    parent_cache_seed: None,
                    parent_config: parent_config(dir.path(), test_route("gpt-5", 10)),
                    parent_origins: SubagentOrigins::default(),
                    parent_items: vec![ConversationItem::User(UserItem {
                        content: "with image".to_string(),
                        images: vec![ImageRef::path(img1.to_string_lossy().into_owned())],
                        prompt_index: Some(1),
                        skill_invocation: None,
                        created_at: None,
                        interjection: false,
                        client_message: None,
                        user_authored_text: None,
                    })],
                    parent_is_mid_turn: false,
                    parent_session_path: parent_jsonl.clone(),
                    parent_session_id: "root-1".to_string(),
                    parent_path: "/root".to_string(),
                    root_session_id: "root-1".to_string(),
                    agent_path: "/root/tiny".to_string(),
                    initial_task: "too small".to_string(),
                    agent_type: None,
                    fork_turns: ForkTurns::All,
                    fork_surface: None,
                    model: None,
                    reasoning_effort: None,
                    role_catalog: RoleCatalog::builtin(),
                    shared_role_catalog: None,
                    default_thinking_level: ThinkingLevel::Medium,
                    live_root_policy: None,
                    caller_taint: None,
                    inbox_drainer: None,
                    waiting_counter: None,
                    waiting_notifier: None,
                    child_control_slot: None,
                },
                Arc::clone(&handle_slot),
                Some(Arc::clone(&staged_slot)),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SubagentError::InvalidArguments(_)));
        let staged = staged_slot.lock().unwrap().take().unwrap();
        assert!(!staged.session_path.exists());
        assert!(!staged.images_dir.exists());

        // 2. Dropping Future mid-await before completion leaves staged artifacts cleaned or handle tracked.
        let gate = SpawnTestGate::new(SpawnPause::BeforeFactoryReturn);
        factory.set_return_gate(Some(gate.clone()));
        let (sampler, _) = scripted_handle(vec![]);
        let sampler_slot = Arc::new(Mutex::new(Some(sampler)));
        let gated_factory = factory
            .clone()
            .with_sampler_factory(move |_| sampler_slot.lock().unwrap().take().unwrap());
        let handle_slot2 = Arc::new(Mutex::new(None));
        let staged_slot2 = Arc::new(Mutex::new(None));
        let fut = gated_factory.create_tracked(
            SpawnRequest {
                parent_cache_lineage: Default::default(),
                parent_cache_seed: None,
                parent_config: parent_config(dir.path(), test_route("gpt-5", 128_000)),
                parent_origins: SubagentOrigins::default(),
                parent_items: vec![],
                parent_is_mid_turn: false,
                parent_session_path: parent_jsonl,
                parent_session_id: "root-1".to_string(),
                parent_path: "/root".to_string(),
                root_session_id: "root-1".to_string(),
                agent_path: "/root/gated".to_string(),
                initial_task: "wait".to_string(),
                agent_type: None,
                fork_turns: ForkTurns::None,
                fork_surface: None,
                model: None,
                reasoning_effort: None,
                role_catalog: RoleCatalog::builtin(),
                shared_role_catalog: None,
                default_thinking_level: ThinkingLevel::Medium,
                live_root_policy: None,
                caller_taint: None,
                inbox_drainer: None,
                waiting_counter: None,
                waiting_notifier: None,
                child_control_slot: None,
            },
            Arc::clone(&handle_slot2),
            Some(Arc::clone(&staged_slot2)),
            None,
        );
        let mut boxed = Box::pin(fut);
        tokio::select! {
            _ = &mut boxed => panic!("should pause at gate"),
            _ = gate.entered.notified() => {}
        }
        // Drop the future at BeforeFactoryReturn: handle was safely parked in handle_slot2!
        drop(boxed);
        let handle = handle_slot2.lock().unwrap().take().unwrap();
        let staged2 = staged_slot2.lock().unwrap().take().unwrap();
        assert_eq!(handle.session_path(), staged2.session_path);
        handle.shutdown().await.unwrap();
    }

    struct DummyFactoryAgentControl;

    #[async_trait]
    impl tools::AgentControl for DummyFactoryAgentControl {
        async fn spawn_agent(
            &self,
            _task_name: &str,
            _message: String,
            _agent_type: Option<&str>,
            _fork_turns: Option<ForkTurns>,
            _model: Option<&str>,
            _reasoning_effort: Option<&str>,
            _caller_turn_id: Option<&str>,
            _caller_call_id: &str,
            _cancel: &tokio_util::sync::CancellationToken,
        ) -> Result<tools::AgentSpawnResult, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn send_agent_message(
            &self,
            _target: &str,
            _message: String,
            _mode: tools::AgentMessageMode,
            _caller_turn_id: Option<&str>,
            _caller_call_id: &str,
            _cancel: &tokio_util::sync::CancellationToken,
        ) -> Result<tools::AgentSendResult, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn interrupt_agent(
            &self,
            _target: &str,
            _caller_turn_id: Option<&str>,
            _caller_call_id: &str,
            _cancel: &tokio_util::sync::CancellationToken,
        ) -> Result<tools::AgentInterruptResult, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn list_agents(
            &self,
            _path_prefix: Option<&str>,
        ) -> Result<tools::AgentListResult, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn wait_agent(
            &self,
            _timeout_ms: u64,
            _cancel: &tokio_util::sync::CancellationToken,
        ) -> Result<tools::AgentWaitResult, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn terminate_agent(
            &self,
            _target_path: &str,
        ) -> Result<tools::TreeCleanupReport, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn shutdown_descendants(&self) -> Result<tools::TreeCleanupReport, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn snapshots(&self) -> Result<Vec<tools::AgentSnapshot>, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        fn has_open_agents(&self) -> bool {
            false
        }

        fn read_transcript(
            &self,
            _target_path: &str,
        ) -> Result<Vec<ConversationItem>, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn list_tree_tasks(&self) -> Result<Vec<tools::TaskRecordSnapshot>, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn read_tree_task_log_page(
            &self,
            _owner_session_id: Option<&str>,
            _task_id: &str,
            _offset: u64,
            _length: usize,
        ) -> Result<tools::TaskLogPage, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }

        async fn kill_tree_task(
            &self,
            _owner_session_id: Option<&str>,
            _task_id: &str,
        ) -> Result<tools::KillOutcome, SubagentError> {
            Err(SubagentError::Runtime("dummy".into()))
        }
    }

    #[tokio::test]
    async fn factory_preview_and_live_agent_match_for_both_none_and_some_control_slot() {
        let dir = tempfile::tempdir().unwrap();
        let sessions_dir = dir.path().join("subagents").join("root-1");
        let parent_jsonl = dir.path().join("root-1.jsonl");
        let perm = Arc::new(RecordingPermission::new());

        let (sampler_none, _) = scripted_handle(vec![]);
        let s_none = Arc::new(Mutex::new(Some(sampler_none)));
        let factory_none = ChildSessionFactory::new(perm.clone(), sessions_dir.clone())
            .with_sampler_factory(move |_| s_none.lock().unwrap().take().unwrap());

        // 1. Worker role with child_control_slot == None.
        let (handle_none, spawned_none) = factory_none
            .create(SpawnRequest {
                parent_cache_lineage: Default::default(),
                parent_cache_seed: None,
                parent_config: parent_config(dir.path(), test_route("gpt-5", 128_000)),
                parent_origins: SubagentOrigins::default(),
                parent_items: vec![],
                parent_is_mid_turn: false,
                parent_session_path: parent_jsonl.clone(),
                parent_session_id: "root-1".to_string(),
                parent_path: "/root".to_string(),
                root_session_id: "root-1".to_string(),
                agent_path: "/root/w_none".to_string(),
                initial_task: "work".to_string(),
                agent_type: Some("default".to_string()),
                fork_turns: ForkTurns::None,
                fork_surface: None,
                model: None,
                reasoning_effort: None,
                role_catalog: RoleCatalog::builtin(),
                shared_role_catalog: None,
                default_thinking_level: ThinkingLevel::Medium,
                live_root_policy: None,
                caller_taint: None,
                inbox_drainer: None,
                waiting_counter: None,
                waiting_notifier: None,
                child_control_slot: None,
            })
            .await
            .unwrap();
        assert!(spawned_none.config.initial_items.is_none());
        let defs_none = handle_none.tool_definitions();
        let items_none = handle_none.items().await.unwrap();
        let (prev_none_sys, _, prev_none_defs) = preview_child_agent_surface(
            &spawned_none.config,
            "/root/w_none",
            &RoleCatalog::builtin(),
            None,
        );
        assert_eq!(defs_none, prev_none_defs);
        assert_eq!(
            items_none[0],
            ConversationItem::system(prev_none_sys.clone())
        );
        for coord in AGENT_COORDINATION_TOOLS {
            assert!(!defs_none.iter().any(|t| t.name == *coord));
            assert!(!prev_none_sys.contains(coord));
        }
        handle_none.shutdown().await.unwrap();

        // 2. Worker role with child_control_slot == Some(...).
        let (sampler_some, _) = scripted_handle(vec![]);
        let s_some = Arc::new(Mutex::new(Some(sampler_some)));
        let factory_some = ChildSessionFactory::new(perm, sessions_dir)
            .with_sampler_factory(move |_| s_some.lock().unwrap().take().unwrap());
        let slot: Arc<dyn tools::AgentControl> = Arc::new(DummyFactoryAgentControl);
        let (handle_some, spawned_some) = factory_some
            .create(SpawnRequest {
                parent_cache_lineage: Default::default(),
                parent_cache_seed: None,
                parent_config: parent_config(dir.path(), test_route("gpt-5", 128_000)),
                parent_origins: SubagentOrigins::default(),
                parent_items: vec![],
                parent_is_mid_turn: false,
                parent_session_path: parent_jsonl,
                parent_session_id: "root-1".to_string(),
                parent_path: "/root".to_string(),
                root_session_id: "root-1".to_string(),
                agent_path: "/root/w_some".to_string(),
                initial_task: "work".to_string(),
                agent_type: Some("default".to_string()),
                fork_turns: ForkTurns::None,
                fork_surface: None,
                model: None,
                reasoning_effort: None,
                role_catalog: RoleCatalog::builtin(),
                shared_role_catalog: None,
                default_thinking_level: ThinkingLevel::Medium,
                live_root_policy: None,
                caller_taint: None,
                inbox_drainer: None,
                waiting_counter: None,
                waiting_notifier: None,
                child_control_slot: Some(Arc::clone(&slot)),
            })
            .await
            .unwrap();
        assert!(spawned_some.config.initial_items.is_none());
        let defs_some = handle_some.tool_definitions();
        let items_some = handle_some.items().await.unwrap();
        let (prev_some_sys, _, prev_some_defs) = preview_child_agent_surface(
            &spawned_some.config,
            "/root/w_some",
            &RoleCatalog::builtin(),
            Some(slot),
        );
        assert_eq!(defs_some, prev_some_defs);
        assert_eq!(
            items_some[0],
            ConversationItem::system(prev_some_sys.clone())
        );
        for coord in AGENT_COORDINATION_TOOLS {
            assert!(defs_some.iter().any(|t| t.name == *coord));
            assert!(prev_some_sys.contains(coord));
        }
        handle_some.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn factory_copies_workspace_image_via_spawn_blocking_and_rejects_cwd_symlink_escape() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let sessions_root = tempfile::Builder::new()
            .prefix("tandrio-factory-sess-")
            .tempdir_in("/tmp")
            .unwrap();
        let sessions_dir = sessions_root.path().join("subagents").join("root-1");
        let parent_jsonl = sessions_root.path().join("root-1.jsonl");

        let tiny_png: [u8; 69] = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81,
            178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        let real_ws_dir = cwd_dir.path().join("assets");
        std::fs::create_dir_all(&real_ws_dir).unwrap();
        let real_ws_img = real_ws_dir.join("diagram.png");
        std::fs::write(&real_ws_img, tiny_png).unwrap();

        let outside_nested = outside_dir.path().join("secret_dir");
        std::fs::create_dir_all(&outside_nested).unwrap();
        let outside_img = outside_nested.join("secret.png");
        std::fs::write(&outside_img, tiny_png).unwrap();

        let evil_link = cwd_dir.path().join("sub_link");
        std::os::unix::fs::symlink(outside_dir.path(), &evil_link).unwrap();
        let escaped_ws_img = evil_link.join("secret_dir").join("secret.png");

        let perm = Arc::new(RecordingPermission::new());
        let factory = ChildSessionFactory::new(perm, sessions_dir);

        // 1. Symlinked intermediate directory inside `cwd` must be rejected!
        let err = match factory
            .create(SpawnRequest {
                parent_cache_lineage: Default::default(),
                parent_cache_seed: None,
                parent_config: parent_config(cwd_dir.path(), test_route("gpt-5", 128_000)),
                parent_origins: SubagentOrigins::default(),
                parent_items: vec![ConversationItem::User(UserItem {
                    content: "look at escaped image".to_string(),
                    images: vec![ImageRef::path(
                        escaped_ws_img.to_string_lossy().into_owned(),
                    )],
                    prompt_index: Some(1),
                    skill_invocation: None,
                    created_at: None,
                    interjection: false,
                    client_message: None,
                    user_authored_text: None,
                })],
                parent_is_mid_turn: false,
                parent_session_path: parent_jsonl.clone(),
                parent_session_id: "root-1".to_string(),
                parent_path: "/root".to_string(),
                root_session_id: "root-1".to_string(),
                agent_path: "/root/evil".to_string(),
                initial_task: "inspect".to_string(),
                agent_type: Some("explorer".to_string()),
                fork_turns: ForkTurns::All,
                fork_surface: None,
                model: None,
                reasoning_effort: None,
                role_catalog: RoleCatalog::builtin(),
                shared_role_catalog: None,
                default_thinking_level: ThinkingLevel::Medium,
                live_root_policy: None,
                caller_taint: None,
                inbox_drainer: None,
                waiting_counter: None,
                waiting_notifier: None,
                child_control_slot: None,
            })
            .await
        {
            Ok((h, _)) => {
                let _ = h.shutdown().await;
                panic!("cwd symlink escape must fail create");
            }
            Err(err) => err,
        };
        assert!(matches!(err, SubagentError::Persistence(_)), "got {err:?}");

        // 2. Real workspace image under `cwd` succeeds across separate roots (`/var` vs `/tmp`).
        let (handle, spawned) = factory
            .create(SpawnRequest {
                parent_cache_lineage: Default::default(),
                parent_cache_seed: None,
                parent_config: parent_config(cwd_dir.path(), test_route("gpt-5", 128_000)),
                parent_origins: SubagentOrigins::default(),
                parent_items: vec![ConversationItem::User(UserItem {
                    content: "look at workspace image".to_string(),
                    images: vec![ImageRef::path(real_ws_img.to_string_lossy().into_owned())],
                    prompt_index: Some(1),
                    skill_invocation: None,
                    created_at: None,
                    interjection: false,
                    client_message: None,
                    user_authored_text: None,
                })],
                parent_is_mid_turn: false,
                parent_session_path: parent_jsonl,
                parent_session_id: "root-1".to_string(),
                parent_path: "/root".to_string(),
                root_session_id: "root-1".to_string(),
                agent_path: "/root/ok".to_string(),
                initial_task: "inspect".to_string(),
                agent_type: Some("explorer".to_string()),
                fork_turns: ForkTurns::All,
                fork_surface: None,
                model: None,
                reasoning_effort: None,
                role_catalog: RoleCatalog::builtin(),
                shared_role_catalog: None,
                default_thinking_level: ThinkingLevel::Medium,
                live_root_policy: None,
                caller_taint: None,
                inbox_drainer: None,
                waiting_counter: None,
                waiting_notifier: None,
                child_control_slot: None,
            })
            .await
            .expect("real workspace image under cwd must copy cleanly");
        assert!(spawned.artifacts.images_dir.join("diagram.png").is_file());
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fork_all_excludes_request_only_file_mentions_and_uncommitted_calls() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        for name in [
            "read",
            "mentioned",
            "edited",
            "open",
            "speculative",
            "child-only",
        ] {
            std::fs::write(cwd.join(name), "before").unwrap();
        }
        let call = |id: &str, name: &str, args: serde_json::Value| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args.to_string(),
        };
        let read =
            |id: &str, path: &str| call(id, "read_file", serde_json::json!({"file_path":path}));
        let write = |id: &str, path: &str| {
            call(
                id,
                "write_file",
                serde_json::json!({"file_path":path,"content":"child"}),
            )
        };
        let replace = |id: &str, path: &str, old: &str, new: &str| {
            call(
                id,
                "edit_file",
                serde_json::json!({"file_path":path,"old_string":old,"new_string":new}),
            )
        };
        let completed = |calls| SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("ok", calls),
        };
        let next = |calls| ScriptedResponse::Events(vec![completed(calls)]);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (sampler, _) = scripted_handle(vec![
            next(vec![
                read("read", "read"),
                read("open", "open"),
                replace("parent", "edited", "before", "parent"),
            ]),
            next(vec![]),
            ScriptedResponse::PrefixGated {
                prefix: vec![SamplingEvent::ToolCallReady {
                    request_id: String::new(),
                    tool_index: 0,
                    call: read("spec", "speculative"),
                }],
                started: started.clone(),
                release: release.clone(),
                suffix: vec![completed(vec![])],
            },
        ]);
        let chat = chat::ChatStateHandle::spawn(cwd.join("parent.jsonl"), "sys".into())
            .await
            .unwrap();
        let parent = crate::AgentHost::new_session_with_handles(
            cwd.clone(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::allow_all()),
            crate::SessionWiring::new(protocol::ProviderScope::new(
                ApiBackend::ChatCompletions,
                "test",
                "gpt-5",
            ))
            .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(
                protocol::ContentBudget::new(2048, 64 * 1024 * 1024),
            )),
        );
        let first = parent
            .submit_prompt("inspect @mentioned and edit @edited".into())
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(6), first.completion)
                .await
                .expect("first.completion timed out")
                .unwrap(),
            TurnOutcome::Completed { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(cwd.join("edited")).unwrap(),
            "parent"
        );
        parent.send(crate::SessionCommand::ReleaseTurn {
            prompt_id: first.prompt_id,
        });
        let pending = parent.submit_prompt("continue".into()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(6), started.notified())
            .await
            .expect("started.notified() timed out");
        // Staged consecutive assistant rows, with an unresolved edit in the
        // earlier row and no committed result for the speculative stream read.
        chat.push_item(ConversationItem::assistant(
            "",
            vec![write("open-edit", "open")],
        ))
        .await
        .unwrap();
        chat.push_item(ConversationItem::assistant(
            "",
            vec![read("other-row", "speculative")],
        ))
        .await
        .unwrap();
        for fork_turns in [ForkTurns::None, ForkTurns::All] {
            let snap = tokio::time::timeout(
                std::time::Duration::from_secs(6),
                parent.snapshot_for_fork(),
            )
            .await
            .expect("parent.snapshot_for_fork() timed out")
            .unwrap();
            assert!(snap.is_mid_turn);
            assert!(chat.working_replay_bundle(false).await.unwrap().0.is_v4);
            let (sampler, _) = scripted_handle(vec![
                next(vec![
                    read("native-child-read", "child-only"),
                    write("confirmed", "read"),
                    write("mention", "mentioned"),
                    write("attachment-edit", "edited"),
                    write("open-edit", "open"),
                    write("speculative", "speculative"),
                ]),
                next(vec![]),
            ]);
            let sampler = Arc::new(Mutex::new(Some(sampler)));
            let factory = ChildSessionFactory::new(
                Arc::new(tools::AtomicPermission::allow_all()),
                cwd.join("children"),
            )
            .with_sampler_factory(move |_| sampler.lock().unwrap().take().unwrap());
            let slot = Arc::new(Mutex::new(None));
            factory
                .create_tracked(
                    SpawnRequest {
                        parent_cache_lineage: Default::default(),
                        parent_cache_seed: None,
                        parent_config: parent_config(&cwd, test_route("gpt-5", 128_000)),
                        parent_origins: snap.origins,
                        parent_items: snap.items,
                        parent_is_mid_turn: snap.is_mid_turn,
                        parent_session_path: snap.session_path,
                        parent_session_id: "parent".into(),
                        parent_path: "/root".into(),
                        root_session_id: "parent".into(),
                        agent_path: "/root/child".into(),
                        initial_task: "update".into(),
                        agent_type: None,
                        fork_turns,
                        fork_surface: None,
                        model: None,
                        reasoning_effort: None,
                        role_catalog: RoleCatalog::builtin(),
                        shared_role_catalog: None,
                        default_thinking_level: ThinkingLevel::Medium,
                        live_root_policy: None,
                        caller_taint: None,
                        inbox_drainer: None,
                        waiting_counter: None,
                        waiting_notifier: None,
                        child_control_slot: None,
                    },
                    slot.clone(),
                    None,
                    Some(snap.file_reads),
                )
                .await
                .unwrap();
            let child = slot.lock().unwrap().take().unwrap();
            let bridge = child.tool_bridge().unwrap();
            assert_eq!(
                *bridge.file_read_initialization().lock().await,
                tools::FileReadInitialization::Ready
            );
            // Reconstruct from the child transcript just as a cold first turn does.
            bridge.file_reads().replace(Default::default());
            *bridge.file_read_initialization().lock().await =
                tools::FileReadInitialization::Pending;
            let child_turn = child.submit_prompt("try editing".into()).unwrap();
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(6), child_turn.completion)
                    .await
                    .expect("child_turn.completion timed out")
                    .unwrap(),
                TurnOutcome::Completed { .. }
            ));
            for (path, expected) in [
                (
                    "read",
                    if fork_turns == ForkTurns::All {
                        "child"
                    } else {
                        "before"
                    },
                ),
                ("open", "before"),
                ("speculative", "before"),
                ("mentioned", "before"),
                ("edited", "parent"),
            ] {
                assert_eq!(
                    std::fs::read_to_string(cwd.join(path)).unwrap(),
                    expected,
                    "{fork_turns:?} {path}"
                );
            }
            let child_path = child.snapshot_for_fork().await.unwrap().session_path;
            tokio::time::timeout(std::time::Duration::from_secs(6), child.shutdown())
                .await
                .expect("child.shutdown() timed out")
                .unwrap();
            child.shutdown_history().await.unwrap();
            let reopened = chat::ChatStateHandle::load(child_path, "sys".into())
                .await
                .unwrap();
            let bundle = reopened.working_replay_bundle(false).await.unwrap().0;
            assert_eq!(bundle.is_v4, fork_turns == ForkTurns::All);
            if bundle.is_v4 {
                let (row, binding) = bundle
                    .tool_result_bindings
                    .iter()
                    .find(|(_, b)| b.provider_call_id == "native-child-read")
                    .expect("native child read persisted with its slot");
                assert_eq!(binding.source, chat::ToolResultSource::Observed);
                assert!(
                    matches!(&bundle.items[*row],ConversationItem::ToolResult(r) if r.content=="1|before" && r.ok==Some(true))
                );
            }
            reopened.shutdown_history().await.unwrap();
        }
        release.notify_one();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), pending.completion)
            .await
            .expect("pending.completion timed out");
        tokio::time::timeout(std::time::Duration::from_secs(6), parent.shutdown())
            .await
            .expect("parent.shutdown() timed out")
            .unwrap();
    }

    #[tokio::test]
    async fn full_role_uses_effective_fork_turns() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        let sessions_dir = ws.join("subagents").join("root-1");
        let parent_jsonl = ws.join("root-1.jsonl");
        let perm = Arc::new(RecordingPermission::new());

        let mut catalog = RoleCatalog::builtin();
        catalog
            .register(agent::AgentRole {
                name: "full_worker".to_string(),
                description: "Full worker".to_string(),
                instructions: "FULL-ROLE-INSTRUCTION-BODY".to_string(),
                prompt_mode: Some(agent::PromptMode::Full),
                fork_turns: Some(ForkTurns::None),
                ..Default::default()
            })
            .unwrap();

        let route = test_route("gpt-5", 128_000);
        let parent_cfg = parent_config(&ws, route);

        let captured_tools = vec![protocol::ToolSpec {
            name: "read_file".to_string(),
            description: "captured read tool".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }];
        let captured_surface_with_env = ForkRequestSurface {
            origins: None,
            effective_system_prompt: "CAPTURED-SYS-PROMPT".to_string(),
            system_spans: Vec::new(),
            tool_specs: captured_tools.clone(),
            inherited_environment_context: Some(
                "<environment_context>CAPTURED-ENV</environment_context>".to_string(),
            ),
            effective_route: parent_cfg.reload_spec.route.clone(),
            effective_thinking_level: None,
        };
        let captured_surface_no_env = ForkRequestSurface {
            origins: None,
            effective_system_prompt: "CAPTURED-SYS-NO-ENV".to_string(),
            system_spans: Vec::new(),
            tool_specs: captured_tools.clone(),
            inherited_environment_context: None,
            effective_route: parent_cfg.reload_spec.route.clone(),
            effective_thinking_level: None,
        };

        async fn run_one_turn(
            handle: &SessionHandle,
            probe: &sampler::ScriptedProbe,
        ) -> protocol::RequestPayload {
            let turn = handle.submit_prompt("execute".into()).unwrap();
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(6), turn.completion)
                    .await
                    .expect("timed out waiting for child turn")
                    .unwrap(),
                TurnOutcome::Completed { .. }
            ));
            probe
                .captured_requests()
                .into_iter()
                .next()
                .expect("expected captured child request")
        }

        // 1. Captured surface with env -> uses captured sys, captured env, captured ordered tools; persists `extend`.
        //    Also verifies scan_agents_and_roles_candidate returns Ok(None) in real child context and cold reload preserves surface.
        {
            let (s1, p1) = scripted_handle(vec![ScriptedResponse::Events(vec![
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "ok",
                        vec![],
                    )]),
                },
            ])]);
            let s1_slot = Arc::new(Mutex::new(Some(s1)));
            let factory = ChildSessionFactory::new(perm.clone(), sessions_dir.clone())
                .with_sampler_factory(move |_| s1_slot.lock().unwrap().take().unwrap());
            let (handle, spawned) = factory
                .create(SpawnRequest {
                    parent_cache_lineage: Default::default(),
                    parent_cache_seed: None,
                    parent_config: parent_cfg.clone(),
                    parent_origins: SubagentOrigins::default(),
                    parent_items: vec![
                        ConversationItem::system("PARENT-HISTORY-SYS"),
                        ConversationItem::user(
                            "<environment_context>PARENT-HISTORY-ENV</environment_context>",
                        ),
                    ],
                    parent_is_mid_turn: false,
                    parent_session_path: parent_jsonl.clone(),
                    parent_session_id: "root-1".to_string(),
                    parent_path: "/root".to_string(),
                    root_session_id: "root-1".to_string(),
                    agent_path: "/root/cap_both".to_string(),
                    initial_task: "task".to_string(),
                    agent_type: Some("full_worker".to_string()),
                    fork_turns: ForkTurns::All,
                    fork_surface: Some(captured_surface_with_env.clone()),
                    model: None,
                    reasoning_effort: None,
                    role_catalog: catalog.clone(),
                    shared_role_catalog: None,
                    default_thinking_level: ThinkingLevel::Medium,
                    live_root_policy: None,
                    caller_taint: None,
                    inbox_drainer: None,
                    waiting_counter: None,
                    waiting_notifier: None,
                    child_control_slot: None,
                })
                .await
                .unwrap();

            assert_eq!(
                spawned.config.prompt_profile.base,
                agent::SystemPromptBase::Builtin
            );
            assert_eq!(spawned.config.reload_spec.definition.prompt_mode, "extend");
            assert_eq!(
                spawned.config.reload_spec.definition.custom_system_prompt,
                None
            );

            // Real child context must return Ok(None) from scan_agents_and_roles_candidate even if files exist.
            std::fs::write(ws.join("AGENTS.md"), "LATE-CHILD-AGENTS-SHOULD-NOT-SCAN\n").unwrap();
            assert!(
                handle
                    .scan_agents_and_roles_candidate_for_test(true)
                    .await
                    .unwrap()
                    .is_none(),
                "child session scan_agents_and_roles_candidate must return Ok(None)"
            );
            std::fs::remove_file(ws.join("AGENTS.md")).unwrap();

            let req = run_one_turn(&handle, &p1).await;
            assert_eq!(
                req.items[0],
                ConversationItem::system("CAPTURED-SYS-PROMPT")
            );
            assert_eq!(
                req.items[1],
                ConversationItem::user("<environment_context>CAPTURED-ENV</environment_context>")
            );
            assert_eq!(req.tools, captured_tools);

            let child_path = handle.session_path();
            let child_id = handle.session_id();
            handle.shutdown().await.unwrap();
            handle.shutdown_history().await.unwrap();

            // Cold recovery with `fork_surface`: uses surface sys, keeps transcript env, and keeps ordered tools.
            let mut reloaded_cfg = spawned.config.clone();
            reloaded_cfg.prompt_profile = reloaded_cfg
                .reload_spec
                .definition
                .to_prompt_profile()
                .unwrap();
            let (s2, p2) = scripted_handle(vec![ScriptedResponse::Events(vec![
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "reloaded-ok",
                        vec![],
                    )]),
                },
            ])]);
            let s2_slot = Arc::new(Mutex::new(Some(s2)));
            let reload_factory = ChildSessionFactory::new(perm.clone(), sessions_dir.clone())
                .with_sampler_factory(move |_| s2_slot.lock().unwrap().take().unwrap());
            let reloaded = reload_factory
                .reload(ReloadRequest {
                    pending_task_cache_key: None,
                    config: reloaded_cfg,
                    origins: SubagentOrigins::default(),
                    session_path: child_path,
                    root_session_id: "root-1".to_string(),
                    parent_session_id: "root-1".to_string(),
                    session_id: child_id,
                    agent_path: "/root/cap_both".to_string(),
                    role_catalog: catalog.clone(),
                    shared_role_catalog: None,
                    live_root_policy: None,
                    caller_taint: None,
                    inbox_drainer: None,
                    waiting_counter: None,
                    waiting_notifier: None,
                    child_control_slot: None,
                })
                .await
                .unwrap();
            let req2 = run_one_turn(&reloaded, &p2).await;
            assert_eq!(
                req2.items[0],
                ConversationItem::system("CAPTURED-SYS-PROMPT")
            );
            assert_eq!(
                req2.items[1],
                ConversationItem::user("<environment_context>CAPTURED-ENV</environment_context>")
            );
            assert_eq!(req2.tools, captured_tools);
            reloaded.shutdown().await.unwrap();
            reloaded.shutdown_history().await.unwrap();
        }

        // 2. Captured surface missing env -> falls back to parent history env; if parent history also lacks env -> falls back to preview env only.
        for (label, parent_items, expected_env_is_parent) in [
            (
                "cap_no_env_parent_env",
                vec![
                    ConversationItem::system("PARENT-SYS"),
                    ConversationItem::user(
                        "<environment_context>PARENT-ONLY-ENV</environment_context>",
                    ),
                ],
                true,
            ),
            (
                "cap_no_env_no_parent_env",
                vec![ConversationItem::system("PARENT-SYS")],
                false,
            ),
        ] {
            let (s, p) = scripted_handle(vec![ScriptedResponse::Events(vec![
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "ok",
                        vec![],
                    )]),
                },
            ])]);
            let s_slot = Arc::new(Mutex::new(Some(s)));
            let factory = ChildSessionFactory::new(perm.clone(), sessions_dir.clone())
                .with_sampler_factory(move |_| s_slot.lock().unwrap().take().unwrap());
            let (handle, spawned) = factory
                .create(SpawnRequest {
                    parent_cache_lineage: Default::default(),
                    parent_cache_seed: None,
                    parent_config: parent_cfg.clone(),
                    parent_origins: SubagentOrigins::default(),
                    parent_items,
                    parent_is_mid_turn: false,
                    parent_session_path: parent_jsonl.clone(),
                    parent_session_id: "root-1".to_string(),
                    parent_path: "/root".to_string(),
                    root_session_id: "root-1".to_string(),
                    agent_path: format!("/root/{label}"),
                    initial_task: "task".to_string(),
                    agent_type: Some("full_worker".to_string()),
                    fork_turns: ForkTurns::All,
                    fork_surface: Some(captured_surface_no_env.clone()),
                    model: None,
                    reasoning_effort: None,
                    role_catalog: catalog.clone(),
                    shared_role_catalog: None,
                    default_thinking_level: ThinkingLevel::Medium,
                    live_root_policy: None,
                    caller_taint: None,
                    inbox_drainer: None,
                    waiting_counter: None,
                    waiting_notifier: None,
                    child_control_slot: None,
                })
                .await
                .unwrap();
            let (_, preview_env, _) = preview_child_agent_surface(
                &spawned.config,
                &format!("/root/{label}"),
                &catalog,
                None,
            );
            let req = run_one_turn(&handle, &p).await;
            assert_eq!(
                req.items[0],
                ConversationItem::system("CAPTURED-SYS-NO-ENV"),
                "{label}"
            );
            let expected_env = if expected_env_is_parent {
                "<environment_context>PARENT-ONLY-ENV</environment_context>".to_string()
            } else {
                preview_env
            };
            assert_eq!(
                req.items[1],
                ConversationItem::user(expected_env),
                "{label}"
            );
            assert_eq!(req.tools, captured_tools, "{label}");
            handle.shutdown().await.unwrap();
            handle.shutdown_history().await.unwrap();
        }

        // 3. Missing captured surface (`fork_surface: None`): single-item fallback per item (system vs env) -> preview.
        for (label, parent_items, expect_parent_sys, expect_parent_env) in [
            (
                "missing_surface_parent_sys_only",
                vec![ConversationItem::system("PARENT-SYS-ONLY")],
                true,
                false,
            ),
            (
                "missing_surface_parent_env_only",
                vec![ConversationItem::user(
                    "<environment_context>PARENT-ENV-ONLY</environment_context>",
                )],
                false,
                true,
            ),
        ] {
            let (s, p) = scripted_handle(vec![ScriptedResponse::Events(vec![
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "ok",
                        vec![],
                    )]),
                },
            ])]);
            let s_slot = Arc::new(Mutex::new(Some(s)));
            let factory = ChildSessionFactory::new(perm.clone(), sessions_dir.clone())
                .with_sampler_factory(move |_| s_slot.lock().unwrap().take().unwrap());
            let (handle, spawned) = factory
                .create(SpawnRequest {
                    parent_cache_lineage: Default::default(),
                    parent_cache_seed: None,
                    parent_config: parent_cfg.clone(),
                    parent_origins: SubagentOrigins::default(),
                    parent_items,
                    parent_is_mid_turn: false,
                    parent_session_path: parent_jsonl.clone(),
                    parent_session_id: "root-1".to_string(),
                    parent_path: "/root".to_string(),
                    root_session_id: "root-1".to_string(),
                    agent_path: format!("/root/{label}"),
                    initial_task: "task".to_string(),
                    agent_type: Some("full_worker".to_string()),
                    fork_turns: ForkTurns::All,
                    fork_surface: None,
                    model: None,
                    reasoning_effort: None,
                    role_catalog: catalog.clone(),
                    shared_role_catalog: None,
                    default_thinking_level: ThinkingLevel::Medium,
                    live_root_policy: None,
                    caller_taint: None,
                    inbox_drainer: None,
                    waiting_counter: None,
                    waiting_notifier: None,
                    child_control_slot: None,
                })
                .await
                .unwrap();
            let (preview_sys, preview_env, preview_tools) = preview_child_agent_surface(
                &spawned.config,
                &format!("/root/{label}"),
                &catalog,
                None,
            );
            assert!(
                preview_sys.contains("You are a Tandrio subagent"),
                "{label}: all+full preview must use Builtin base: {preview_sys}"
            );
            let req = run_one_turn(&handle, &p).await;
            let expected_sys = if expect_parent_sys {
                "PARENT-SYS-ONLY".to_string()
            } else {
                preview_sys
            };
            let expected_env = if expect_parent_env {
                "<environment_context>PARENT-ENV-ONLY</environment_context>".to_string()
            } else {
                preview_env
            };
            assert_eq!(
                req.items[0],
                ConversationItem::system(expected_sys),
                "{label}"
            );
            assert_eq!(
                req.items[1],
                ConversationItem::user(expected_env),
                "{label}"
            );
            assert_eq!(req.tools, preview_tools, "{label}");
            handle.shutdown().await.unwrap();
            handle.shutdown_history().await.unwrap();
        }

        // 4. `ForkTurns::None` + `Full`: uses Custom body on create & cold reload, persists `full`.
        {
            let (s1, p1) = scripted_handle(vec![ScriptedResponse::Events(vec![
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "ok",
                        vec![],
                    )]),
                },
            ])]);
            let s1_slot = Arc::new(Mutex::new(Some(s1)));
            let factory = ChildSessionFactory::new(perm.clone(), sessions_dir.clone())
                .with_sampler_factory(move |_| s1_slot.lock().unwrap().take().unwrap());
            let (handle, spawned) = factory
                .create(SpawnRequest {
                    parent_cache_lineage: Default::default(),
                    parent_cache_seed: None,
                    parent_config: parent_cfg,
                    parent_origins: SubagentOrigins::default(),
                    parent_items: vec![ConversationItem::system("PARENT-SHOULD-NOT-LEAK")],
                    parent_is_mid_turn: false,
                    parent_session_path: parent_jsonl,
                    parent_session_id: "root-1".to_string(),
                    parent_path: "/root".to_string(),
                    root_session_id: "root-1".to_string(),
                    agent_path: "/root/none_full".to_string(),
                    initial_task: "task".to_string(),
                    agent_type: Some("full_worker".to_string()),
                    fork_turns: ForkTurns::None,
                    fork_surface: None,
                    model: None,
                    reasoning_effort: None,
                    role_catalog: catalog.clone(),
                    shared_role_catalog: None,
                    default_thinking_level: ThinkingLevel::Medium,
                    live_root_policy: None,
                    caller_taint: None,
                    inbox_drainer: None,
                    waiting_counter: None,
                    waiting_notifier: None,
                    child_control_slot: None,
                })
                .await
                .unwrap();

            assert_eq!(
                spawned.config.prompt_profile.base,
                agent::SystemPromptBase::Custom("FULL-ROLE-INSTRUCTION-BODY".to_string())
            );
            assert_eq!(spawned.config.reload_spec.definition.prompt_mode, "full");
            assert_eq!(
                spawned
                    .config
                    .reload_spec
                    .definition
                    .custom_system_prompt
                    .as_deref(),
                Some("FULL-ROLE-INSTRUCTION-BODY")
            );
            let (preview_sys, preview_env, preview_tools) =
                preview_child_agent_surface(&spawned.config, "/root/none_full", &catalog, None);
            assert!(preview_sys
                .starts_with("FULL-ROLE-INSTRUCTION-BODY\n\n## Host Security Invariants"));
            let req = run_one_turn(&handle, &p1).await;
            assert_eq!(req.items[0], ConversationItem::system(preview_sys.clone()));
            assert_eq!(req.items[1], ConversationItem::user(preview_env.clone()));
            assert_eq!(req.tools, preview_tools);

            let child_path = handle.session_path();
            let child_id = handle.session_id();
            handle.shutdown().await.unwrap();
            handle.shutdown_history().await.unwrap();

            let mut reloaded_cfg = spawned.config.clone();
            reloaded_cfg.prompt_profile = reloaded_cfg
                .reload_spec
                .definition
                .to_prompt_profile()
                .unwrap();
            let (s2, p2) = scripted_handle(vec![ScriptedResponse::Events(vec![
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "reloaded-ok",
                        vec![],
                    )]),
                },
            ])]);
            let s2_slot = Arc::new(Mutex::new(Some(s2)));
            let reload_factory = ChildSessionFactory::new(perm, sessions_dir)
                .with_sampler_factory(move |_| s2_slot.lock().unwrap().take().unwrap());
            let reloaded = reload_factory
                .reload(ReloadRequest {
                    pending_task_cache_key: None,
                    config: reloaded_cfg,
                    origins: SubagentOrigins::default(),
                    session_path: child_path,
                    root_session_id: "root-1".to_string(),
                    parent_session_id: "root-1".to_string(),
                    session_id: child_id,
                    agent_path: "/root/none_full".to_string(),
                    role_catalog: catalog,
                    shared_role_catalog: None,
                    live_root_policy: None,
                    caller_taint: None,
                    inbox_drainer: None,
                    waiting_counter: None,
                    waiting_notifier: None,
                    child_control_slot: None,
                })
                .await
                .unwrap();
            let req2 = run_one_turn(&reloaded, &p2).await;
            assert_eq!(req2.items[0], ConversationItem::system(preview_sys));
            assert_eq!(req2.items[1], ConversationItem::user(preview_env));
            assert_eq!(req2.tools, preview_tools);
            reloaded.shutdown().await.unwrap();
            reloaded.shutdown_history().await.unwrap();
        }
    }
}
