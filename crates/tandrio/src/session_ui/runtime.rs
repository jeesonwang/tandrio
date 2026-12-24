use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use mcp::McpServerInfo;
use protocol::{ConversationItem, ThinkingLevel};
use sampler::SamplerConfig;
use shell::session::{LiveRouteConfig, RouteCatalogOrigins, RouteOriginBinding};
use shell::{
    route_snapshot_from_sampler, PermissionMode, ProviderOrigin, RestoredQueueItem, RewindReport,
    RouteSnapshot, SessionEvent, SessionHandle, SessionWiring, SmallModelRoute, SubagentOrigins,
    TurnKey, WorkspaceTrust,
};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot};

use crate::config::{
    available_provider_count, FollowUpBehavior, ProcessEndpointInputs, ProviderCatalog,
    RunEditCards, ShowTimestamps, ThemePreference, WorktreePreference,
};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::question_ui::QuestionAsk;
use crate::settings_menu::StartupWrite;
use crate::tui::{model_status_label, SystemKind};
use crate::ui::{
    OverlayCommand, OverlayKind, OverlayRefresh, PromptQueueView, ResumeOverlayUpdate,
    ResumePreviewRequest, ResumeScanStatus, ResumeScanUpdate, SessionPickerEntry, SessionView,
};

use super::overlay_build::{
    entry_from_scan_meta, report_unreadable_picker_sessions, session_operation_error,
};
use super::restore::RestoreCapture;
use super::session_ops::{SessionFactory, SessionReplacePhase};

pub(crate) const RESUME_SCAN_BATCH_SIZE: usize = 32;
// Stop receiving ordinary input at this boundary. The bounded source lanes
// retain later events while controls remain reachable.
pub(crate) const ROUTE_INPUT_QUEUE_CAPACITY: usize = crate::ui::SESSION_INPUT_CHANNEL_CAPACITY;

#[cfg(test)]
pub(crate) trait ResumeScanTestHooks: Send + Sync {
    fn batch_size(&self) -> Option<usize> {
        None
    }
    fn on_scan_start(&self, _generation: u64, _dir: &Path) {}
    fn on_scan_finish(&self, _generation: u64, _dir: &Path) {}
    fn on_list_dir(&self, _dir: &Path) -> Option<std::io::Result<Vec<PathBuf>>> {
        None
    }
    fn on_cancel_poll(&self, _generation: u64, _path: &Path) {}
    fn on_before_inspect_candidate(
        &self,
        _generation: u64,
        _path: &Path,
        _should_cancel: &dyn Fn() -> bool,
    ) {
    }
    fn on_after_inspect_candidate(&self, _generation: u64, _path: &Path, _cancelled: bool) {}
    fn on_before_preview(&self, _request: &ResumePreviewRequest, _path: &Path) {}
}

pub(crate) struct ResumePreviewOutcome {
    pub request: ResumePreviewRequest,
    pub result: Result<Vec<chat::TranscriptPreviewLine>, String>,
}

pub(crate) struct ResumeScanWorkerEvent {
    pub update: ResumeScanUpdate,
    pub recovery_error: Option<String>,
    pub entry_paths: Vec<(String, PathBuf)>,
}

struct ResumeScanJob {
    generation: u64,
    session_dir: PathBuf,
    current_session: PathBuf,
    #[cfg(test)]
    hooks: Option<Arc<dyn ResumeScanTestHooks>>,
}

struct ResumeWorkerState {
    pending: Option<ResumeScanJob>,
    shutdown: bool,
}

pub(crate) struct ResumeScanWorker {
    active_generation: Arc<AtomicU64>,
    state: Arc<(Mutex<ResumeWorkerState>, Condvar)>,
    tx: mpsc::UnboundedSender<ResumeScanWorkerEvent>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ResumeScanWorker {
    pub(crate) fn new(tx: mpsc::UnboundedSender<ResumeScanWorkerEvent>) -> Self {
        Self {
            active_generation: Arc::new(AtomicU64::new(0)),
            state: Arc::new((
                Mutex::new(ResumeWorkerState {
                    pending: None,
                    shutdown: false,
                }),
                Condvar::new(),
            )),
            tx,
            thread: None,
        }
    }

    fn ensure_started(&mut self) {
        if self.thread.is_some() {
            return;
        }
        let active_generation = Arc::clone(&self.active_generation);
        let state = Arc::clone(&self.state);
        let tx = self.tx.clone();
        match std::thread::Builder::new()
            .name("resume-scan-worker".into())
            .spawn(move || resume_scan_worker_loop(active_generation, state, tx))
        {
            Ok(handle) => {
                self.thread = Some(handle);
            }
            Err(err) => {
                tracing::warn!("failed to spawn resume scan worker: {err}");
            }
        }
    }

    fn set_active_generation(&self, generation: u64) {
        self.active_generation.store(generation, Ordering::Release);
    }

    fn submit(&mut self, job: ResumeScanJob) {
        self.ensure_started();
        let (lock, condvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if guard.shutdown {
            return;
        }
        if self.thread.is_none() {
            let generation = job.generation;
            let _ = self.tx.send(ResumeScanWorkerEvent {
                update: ResumeScanUpdate {
                    generation,
                    status: ResumeScanStatus::DirectoryError(
                        "failed to start resume scan worker".into(),
                    ),
                },
                recovery_error: None,
                entry_paths: Vec::new(),
            });
            return;
        }
        // Keep only the latest scan request when repeated opens occur.
        guard.pending = Some(job);
        condvar.notify_one();
    }

    fn cancel(&self) {
        self.active_generation.store(0, Ordering::Release);
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending = None;
    }
}

impl Drop for ResumeScanWorker {
    fn drop(&mut self) {
        self.active_generation.store(0, Ordering::Release);
        {
            let (lock, condvar) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            guard.pending = None;
            guard.shutdown = true;
            condvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            if std::thread::current().id() != handle.thread().id() {
                let _ = handle.join();
            }
        }
    }
}

fn resume_scan_worker_loop(
    active_generation: Arc<AtomicU64>,
    state: Arc<(Mutex<ResumeWorkerState>, Condvar)>,
    tx: mpsc::UnboundedSender<ResumeScanWorkerEvent>,
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok();
    loop {
        let job = {
            let (lock, condvar) = &*state;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            while guard.pending.is_none() && !guard.shutdown {
                guard = condvar.wait(guard).unwrap_or_else(|p| p.into_inner());
            }
            if guard.shutdown {
                break;
            }
            guard.pending.take()
        };
        let Some(job) = job else {
            continue;
        };
        if active_generation.load(Ordering::Acquire) != job.generation {
            continue;
        }
        run_resume_scan_job(job, &active_generation, rt.as_ref(), &tx);
    }
}

fn run_resume_scan_job(
    job: ResumeScanJob,
    active_generation: &AtomicU64,
    rt: Option<&tokio::runtime::Runtime>,
    tx: &mpsc::UnboundedSender<ResumeScanWorkerEvent>,
) {
    #[cfg(test)]
    struct ScanHookGuard<'a> {
        hooks: Option<&'a Arc<dyn ResumeScanTestHooks>>,
        generation: u64,
        dir: &'a Path,
    }
    #[cfg(test)]
    impl Drop for ScanHookGuard<'_> {
        fn drop(&mut self) {
            if let Some(hooks) = self.hooks {
                hooks.on_scan_finish(self.generation, self.dir);
            }
        }
    }

    #[cfg(test)]
    if let Some(hooks) = job.hooks.as_ref() {
        hooks.on_scan_start(job.generation, &job.session_dir);
    }
    #[cfg(test)]
    let _hook_guard = ScanHookGuard {
        hooks: job.hooks.as_ref(),
        generation: job.generation,
        dir: &job.session_dir,
    };

    let cancelled_now = || active_generation.load(Ordering::Acquire) != job.generation;
    if cancelled_now() {
        return;
    }

    let recovery_error = rt
        .and_then(|runtime| {
            runtime
                .block_on(chat::recover_history_deletions(&job.session_dir))
                .err()
        })
        .map(|err| format!("Cannot finish deleting session history: {err}"));
    if cancelled_now() {
        return;
    }

    #[cfg(test)]
    let hook_paths = job
        .hooks
        .as_ref()
        .and_then(|hooks| hooks.on_list_dir(&job.session_dir));
    #[cfg(not(test))]
    let hook_paths: Option<std::io::Result<Vec<PathBuf>>> = None;

    let paths = match hook_paths {
        Some(Ok(paths)) => {
            if cancelled_now() {
                return;
            }
            paths
        }
        Some(Err(err)) => {
            if cancelled_now() {
                return;
            }
            let _ = tx.send(ResumeScanWorkerEvent {
                update: ResumeScanUpdate {
                    generation: job.generation,
                    status: ResumeScanStatus::DirectoryError(err.to_string()),
                },
                recovery_error,
                entry_paths: Vec::new(),
            });
            return;
        }
        None => {
            let mut list_cancel = || active_generation.load(Ordering::Acquire) != job.generation;
            match chat::list_session_paths_cancellable(&job.session_dir, &mut list_cancel) {
                Ok(chat::ScanOutcome::Completed(paths)) => paths,
                Ok(chat::ScanOutcome::Cancelled) => return,
                Err(err) => {
                    if cancelled_now() {
                        return;
                    }
                    let _ = tx.send(ResumeScanWorkerEvent {
                        update: ResumeScanUpdate {
                            generation: job.generation,
                            status: ResumeScanStatus::DirectoryError(err.to_string()),
                        },
                        recovery_error,
                        entry_paths: Vec::new(),
                    });
                    return;
                }
            }
        }
    };

    #[cfg(test)]
    let batch_size = job
        .hooks
        .as_ref()
        .and_then(|hooks| hooks.batch_size())
        .unwrap_or(RESUME_SCAN_BATCH_SIZE)
        .max(1);
    #[cfg(not(test))]
    let batch_size = RESUME_SCAN_BATCH_SIZE;

    let now = std::time::SystemTime::now();
    let mut batch: Vec<SessionPickerEntry> = Vec::with_capacity(batch_size);
    let mut entry_paths: Vec<(String, PathBuf)> = Vec::with_capacity(batch_size);
    let mut unreadable = 0usize;

    for path in paths
        .into_iter()
        .filter(|path| path != &job.current_session)
    {
        if cancelled_now() {
            return;
        }
        #[cfg(test)]
        if let Some(hooks) = job.hooks.as_ref() {
            let check = || active_generation.load(Ordering::Acquire) != job.generation;
            hooks.on_before_inspect_candidate(job.generation, &path, &check);
        }
        if cancelled_now() {
            return;
        }
        let outcome = {
            let mut inspect_cancel = || {
                #[cfg(test)]
                if let Some(hooks) = job.hooks.as_ref() {
                    hooks.on_cancel_poll(job.generation, &path);
                }
                active_generation.load(Ordering::Acquire) != job.generation
            };
            chat::inspect_resume_log_cancellable(&path, &mut inspect_cancel)
        };
        let was_cancelled = matches!(outcome, chat::ScanOutcome::Cancelled);
        #[cfg(test)]
        if let Some(hooks) = job.hooks.as_ref() {
            hooks.on_after_inspect_candidate(job.generation, &path, was_cancelled);
        }
        if was_cancelled || cancelled_now() {
            return;
        }
        let chat::ScanOutcome::Completed(eligibility) = outcome else {
            return;
        };
        match eligibility {
            chat::ResumeEligibility::Resumable(meta) => {
                let Some(entry) = entry_from_scan_meta(path, meta, now) else {
                    continue;
                };
                entry_paths.push((entry.session_id(), entry.path.clone()));
                batch.push(entry);
                if batch.len() >= batch_size {
                    if cancelled_now() {
                        return;
                    }
                    let _ = tx.send(ResumeScanWorkerEvent {
                        update: ResumeScanUpdate {
                            generation: job.generation,
                            status: ResumeScanStatus::Batch(std::mem::take(&mut batch)),
                        },
                        recovery_error: None,
                        entry_paths: std::mem::take(&mut entry_paths),
                    });
                }
            }
            chat::ResumeEligibility::NoValidUserTurn => {}
            chat::ResumeEligibility::Unreadable(chat::ChatError::Io(err))
                if err.kind() == std::io::ErrorKind::NotFound => {}
            chat::ResumeEligibility::Unreadable(_) => {
                unreadable += 1;
            }
        }
    }

    if cancelled_now() {
        return;
    }
    if !batch.is_empty() {
        let _ = tx.send(ResumeScanWorkerEvent {
            update: ResumeScanUpdate {
                generation: job.generation,
                status: ResumeScanStatus::Batch(batch),
            },
            recovery_error: None,
            entry_paths,
        });
    }
    if cancelled_now() {
        return;
    }
    let _ = tx.send(ResumeScanWorkerEvent {
        update: ResumeScanUpdate {
            generation: job.generation,
            status: ResumeScanStatus::Finished { unreadable },
        },
        recovery_error,
        entry_paths: Vec::new(),
    });
}

pub(crate) struct CancelWait {
    pub rx: oneshot::Receiver<Vec<RestoredQueueItem>>,
    pub restore: Option<RestoreCapture>,
    pub exit_ack: bool,
    /// This ack must clear prompts that never appeared in the queue view.
    pub ack_clears_unconfirmed: bool,
}

pub(crate) struct StatusSnapshot {
    /// `/status` model row and the unhosted `model {label}` line.
    /// Bare id, or `(provider) id` when more than one provider has models.
    pub(crate) model: String,
    pub(crate) route_name: String,
    pub(crate) model_id: String,
    pub(crate) reasoning: bool,
    pub(crate) thinking: Option<ThinkingLevel>,
    pub(crate) effort_auto: bool,
    pub(crate) thinking_map: BTreeMap<ThinkingLevel, String>,
    pub(crate) accepts_images: bool,
    pub(crate) max_completion_tokens: u32,
    pub(crate) used_tokens: Option<u64>,
    pub(crate) cache_usage: shell::CacheUsageSnapshot,
    /// The effective switch shown by `/status`. Hit details belong to `/context`.
    pub(crate) prompt_cache_enabled: bool,
    pub(crate) context_window: Option<u64>,
    pub(crate) auto_compact_threshold_percent: u8,
    pub(crate) base_url: String,
    pub(crate) small_model: SmallModelRoute,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum AfterCancel {
    #[default]
    None,
    Exit(i32),
    Delete,
}

pub(crate) struct SubagentSubmitResult {
    pub root_session_id: String,
    pub session_id: String,
    pub agent_path: String,
    pub draft_generation: u64,
    pub refresh_skills: bool,
    pub outcome: Result<tools::SubagentUserSubmitOutcome, String>,
}

pub(crate) struct SubagentCancelResult {
    pub root_session_id: String,
    pub session_id: String,
    pub expected_turn_id: Option<String>,
    pub outcome: shell::HostCancelOutcome,
}

/// Route list and default thinking shared with the session factory.
#[derive(Clone)]
struct SharedRouteCatalog {
    inner: Arc<Mutex<SharedRouteCatalogInner>>,
}

struct SharedRouteCatalogInner {
    prompt_cache_enabled: Option<bool>,
    routes: Vec<RouteSnapshot>,
    default_thinking_level: ThinkingLevel,
    origins: SubagentOrigins,
    child_resolver: Option<Arc<dyn shell::ChildConfigResolver>>,
    small_model: SmallModelRoute,
}

pub(crate) struct RootSessionConfig {
    pub startup: RouteSnapshot,
    pub prompt_cache_enabled: Option<bool>,
    pub chosen: RouteSnapshot,
    pub routes: Vec<RouteSnapshot>,
    pub default_thinking_level: ThinkingLevel,
    pub origins: SubagentOrigins,
    pub catalog_provider_origins: BTreeMap<String, ProviderOrigin>,
}

/// Process startup route, plus the live route `/new` and `/clear` read at call time.
#[derive(Clone)]
pub(crate) struct RouteMemory {
    pub startup: RouteSnapshot,
    pub live: Arc<Mutex<RouteSnapshot>>,
    catalog: SharedRouteCatalog,
    pub live_config: LiveRouteConfig,
    pub startup_origin: Option<ProviderOrigin>,
    /// Startup `--api` / `--base-url` / env overrides reapplied by `/model` and `/reload`.
    pub endpoint_inputs: ProcessEndpointInputs,
}

impl RouteMemory {
    pub(crate) fn from_wiring(wiring: &SessionWiring, sampler: &SamplerConfig) -> Self {
        let small_model = wiring.small_model().clone();
        let routing = wiring.routing();
        let startup_origin = routing
            .startup_route
            .as_ref()
            .or(routing.active_route.as_ref())
            .and_then(|route| {
                wiring
                    .subagent_origins()
                    .providers
                    .get(&route.route_name)
                    .cloned()
            });
        let child_resolver = wiring.child_config_resolver();
        if let Some(ref resolver) = child_resolver {
            resolver.sync_catalog_provider_origins(&wiring.subagent_origins().providers);
        }
        let catalog = SharedRouteCatalog {
            inner: Arc::new(Mutex::new(SharedRouteCatalogInner {
                prompt_cache_enabled: None,
                routes: routing.routes.clone(),
                default_thinking_level: routing.default_thinking_level,
                origins: wiring.subagent_origins().clone(),
                child_resolver,
                small_model,
            })),
        };
        if let Some(startup) = routing.startup_route.clone() {
            if let Some(live) = routing.live_route.clone() {
                return Self {
                    startup,
                    live,
                    catalog,
                    live_config: Arc::new(Mutex::new(None)),
                    startup_origin,
                    endpoint_inputs: ProcessEndpointInputs::default(),
                };
            }
        }
        let startup = match routing.startup_route.clone() {
            Some(startup) => startup,
            None => route_snapshot_from_sampler(sampler),
        };
        let live = match routing.live_route.clone() {
            Some(live) => live,
            None => Arc::new(Mutex::new(startup.clone())),
        };
        Self {
            startup,
            live,
            catalog,
            live_config: Arc::new(Mutex::new(None)),
            startup_origin,
            endpoint_inputs: ProcessEndpointInputs::default(),
        }
    }

    pub(crate) fn routes(&self) -> Vec<RouteSnapshot> {
        self.catalog
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .routes
            .clone()
    }

    pub(crate) fn default_thinking_level(&self) -> ThinkingLevel {
        self.catalog
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .default_thinking_level
    }

    pub(crate) fn small_model(&self) -> SmallModelRoute {
        self.catalog
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .small_model
            .clone()
    }

    pub(crate) fn set_small_model(&self, route: SmallModelRoute) {
        self.catalog
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .small_model = route;
    }

    pub(crate) fn set_routes(
        &self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
    ) {
        let mut guard = self
            .catalog
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.routes = routes;
        guard.default_thinking_level = default_thinking_level;
        if let Some(ref resolver) = guard.child_resolver {
            resolver.sync_catalog_routes(&guard.routes);
        }
    }

    pub(crate) fn set_catalog_with_provider_origins(
        &self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
        providers: BTreeMap<String, ProviderOrigin>,
        prompt_cache_enabled: bool,
    ) {
        let mut guard = self
            .catalog
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.routes = routes;
        guard.default_thinking_level = default_thinking_level;
        guard.prompt_cache_enabled = Some(prompt_cache_enabled);
        guard.origins.providers = providers;
        if let Some(ref resolver) = guard.child_resolver {
            resolver.sync_catalog_with_prompt_cache(&guard.routes, prompt_cache_enabled);
            resolver.sync_catalog_provider_origins(&guard.origins.providers);
        }
    }

    pub(crate) fn configuration_for_call(&self, resume: bool) -> RootSessionConfig {
        let guard = self
            .catalog
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut config = RootSessionConfig {
            startup: self.startup.clone(),
            prompt_cache_enabled: guard.prompt_cache_enabled,
            chosen: self.for_call(resume),
            routes: guard.routes.clone(),
            default_thinking_level: guard.default_thinking_level,
            origins: guard.origins.clone(),
            catalog_provider_origins: guard.origins.providers.clone(),
        };
        drop(guard);
        if !resume {
            if let Some(active) = self
                .live_config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            {
                let route = active.route;
                match active.origins.providers.get(&route.route_name) {
                    Some(origin) => {
                        config
                            .origins
                            .providers
                            .insert(route.route_name.clone(), origin.clone());
                    }
                    None => {
                        config.origins.providers.remove(&route.route_name);
                    }
                }
                config.chosen = route;
            }
        }
        if let Some(global) = config.prompt_cache_enabled {
            config.startup.endpoint.apply_prompt_cache_switch(global);
            config.chosen.endpoint.apply_prompt_cache_switch(global);
        }
        config
    }

    pub(crate) fn route_catalog_origins(
        &self,
        providers: BTreeMap<String, ProviderOrigin>,
        bind_active: Option<RouteOriginBinding>,
        prompt_cache_enabled: Option<bool>,
    ) -> RouteCatalogOrigins {
        RouteCatalogOrigins {
            prompt_cache_enabled,
            providers,
            startup: self.startup_origin.clone(),
            live: self.live_config.clone(),
            bind_active,
        }
    }

    /// Fill missing slots on `wiring` from `sampler` without replacing a slot already set.
    pub(crate) fn install(wiring: &mut SessionWiring, sampler: &SamplerConfig) -> Self {
        let memory = Self::from_wiring(wiring, sampler);
        let routing = wiring.routing_mut();
        if routing.startup_route.is_none() {
            routing.startup_route = Some(memory.startup.clone());
        }
        if routing.live_route.is_none() {
            routing.live_route = Some(memory.live.clone());
        }
        if routing.active_route.is_none() {
            routing.active_route = Some(memory.for_call(false));
        }
        memory
    }

    pub(crate) fn for_call(&self, resume: bool) -> RouteSnapshot {
        if resume {
            return self.startup.clone();
        }
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

pub(super) struct RouteHealthCheck {
    pub failure: String,
    pub rx: oneshot::Receiver<bool>,
}

pub(crate) struct RouteReceipt {
    pub(crate) resolved: crate::config::ResolvedModel,
    pub(crate) same: bool,
    pub(crate) endpoint_changed: bool,
    pub(crate) matched_route: Option<shell::RouteSnapshot>,
    pub(crate) reload_summary: Option<String>,
    pub(super) reload_small_model: Option<Box<SmallModelRoute>>,
    pub(crate) rx: oneshot::Receiver<Result<shell::RouteChange, String>>,
    // Retain the failed receipt and the in-flight query across select! polls.
    pub(super) health: Option<RouteHealthCheck>,
    pub(crate) session_id: String,
    pub(crate) request_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveSessionPermission {
    pub workspace: Option<protocol::WorkspaceIdentity>,
    pub configured: PermissionMode,
    pub effective: PermissionMode,
    pub trust: WorkspaceTrust,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PermissionModeViewState {
    pub root_session_id: String,
    pub root_workspace: Option<protocol::WorkspaceIdentity>,
    pub sessions: HashMap<String, EffectiveSessionPermission>,
}

/// A fixed window keeps a stream of completions from delaying feedback indefinitely.
pub(crate) struct TaskCompletions {
    pub deadline: tokio::time::Instant,
    label: String,
    count: usize,
}

impl TaskCompletions {
    pub fn message(&self) -> String {
        if self.count == 1 {
            format!("Task completed · {}", self.label)
        } else {
            format!("{} tasks completed · /tasks", self.count)
        }
    }
}

pub(crate) enum WorktreeOutput {
    Empty,
    List {
        revision: Option<u64>,
        lines: Vec<crate::ui::WorktreeRow>,
    },
    Report(String),
}

/// Keep the existing busy guard until the snapshot has arrived. The receiver and
/// deadline survive cancellation of the select branch on every input or frame.
pub(crate) enum RewindOperation {
    Applying(oneshot::Receiver<RewindReport>),
    Refreshing {
        response: oneshot::Receiver<Result<chat::HistorySnapshot, String>>,
        deadline: tokio::time::Instant,
        retry: bool,
        report: Option<Box<RewindReport>>,
    },
}

pub(crate) enum RewindUpdate {
    Applied(Option<Box<RewindReport>>),
    Refreshed(Result<chat::HistorySnapshot, String>),
}

impl RewindOperation {
    pub fn refresh(handle: &SessionHandle, report: Option<Box<RewindReport>>, retry: bool) -> Self {
        let (respond_to, response) = oneshot::channel();
        handle.send(shell::SessionCommand::GetItems { respond_to });
        Self::Refreshing {
            response,
            report,
            retry,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(2),
        }
    }

    pub async fn recv(&mut self) -> RewindUpdate {
        match self {
            Self::Applying(rx) => RewindUpdate::Applied(rx.await.ok().map(Box::new)),
            Self::Refreshing {
                response, deadline, ..
            } => {
                RewindUpdate::Refreshed(match tokio::time::timeout_at(*deadline, response).await {
                    Ok(Ok(items)) => items,
                    Ok(Err(_)) => Err("session actor closed".into()),
                    Err(_) => Err("history read timed out".into()),
                })
            }
        }
    }
}

pub(crate) struct DeferredWorktrees {
    pub lines: Vec<crate::ui::WorktreeRow>,
    pub at: std::time::Instant,
}

pub(crate) struct SessionRuntime {
    pub handle: SessionHandle,
    pub permission: Arc<InteractivePermission>,
    pub factory: SessionFactory,
    pub config_path: Option<PathBuf>,
    pub skill_user_dir: Option<PathBuf>,
    pub skill_home: Option<PathBuf>,
    pub queue: PromptQueueView,
    pub active_ask: Option<PermissionAsk>,
    pub queued_asks: VecDeque<PermissionAsk>,
    pub active_question: Option<QuestionAsk>,
    pub queued_questions: VecDeque<QuestionAsk>,
    pub guidance_editing_prompt: Option<uuid::Uuid>,
    pub cancel_wait: Option<CancelWait>,
    pub compact_rx: Option<oneshot::Receiver<Result<bool, String>>>,
    pub rewind_rx: Option<RewindOperation>,
    pub stale_history: bool,
    pub mcp_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub mcp_cache: Vec<McpServerInfo>,
    pub skills_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skill_toggle_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skills_cache: Vec<SkillInfo>,
    pub reload_rx: Option<oneshot::Receiver<Result<String, String>>>,
    pub deferred_worktrees: Option<DeferredWorktrees>,
    pub worktree_rx: Option<oneshot::Receiver<Result<WorktreeOutput, String>>>,
    pub delete_rx: Option<oneshot::Receiver<Result<(), shell::DeleteError>>>,
    pub route_receipt: Option<RouteReceipt>,
    pub route_input_queue: VecDeque<crate::ui::InputEvent>,
    pub route_request_sequence: u64,
    pub replaying_route_inputs: bool,
    pub route_input_replay_cancelled: bool,
    pub pending_delete: bool,
    pub pending_rewind: Option<u64>,
    pub after_cancel: AfterCancel,
    pub pending_line: Option<String>,
    pub replace_phase: Option<SessionReplacePhase>,
    pub status: StatusSnapshot,
    pub catalog: ProviderCatalog,
    pub follow_up: FollowUpBehavior,
    pub running_key: Option<TurnKey>,
    pub echoed: HashSet<String>,
    pub shown_config_warnings: HashSet<String>,
    pub reported_completed_tasks: HashSet<String>,
    pub task_refresh_error: Option<String>,
    pub task_completions: Option<TaskCompletions>,
    pub startup_model: StartupWrite,
    pub startup_choices: Vec<StartupWrite>,
    pub startup_catalog_loaded: bool,
    pub images_omitted_noted: bool,
    pub theme: ThemePreference,
    pub run_edit: RunEditCards,
    pub show_timestamps: ShowTimestamps,
    pub worktree_mode: WorktreePreference,
    pub worktree_clone_deps: bool,
    pub live_auto_compact_threshold: Arc<AtomicU8>,
    pub route_memory: RouteMemory,
    pub effective_permission: PermissionModeViewState,
    pub in_flight_subagent_cancels: HashSet<(String, Option<String>)>,
    pub in_flight_subagent_submits: HashSet<(String, u64)>,
    pub subagent_submit_tx: mpsc::UnboundedSender<SubagentSubmitResult>,
    pub subagent_submit_rx: mpsc::UnboundedReceiver<SubagentSubmitResult>,
    pub subagent_cancel_tx: mpsc::UnboundedSender<SubagentCancelResult>,
    pub subagent_cancel_rx: mpsc::UnboundedReceiver<SubagentCancelResult>,
    pub resume_scan_generation: u64,
    pub resume_overlay_active: bool,
    pub resume_scanned_paths: BTreeMap<String, PathBuf>,
    pub resume_scan_rx: mpsc::UnboundedReceiver<ResumeScanWorkerEvent>,
    pub resume_preview_tx: mpsc::UnboundedSender<ResumePreviewOutcome>,
    pub resume_preview_rx: mpsc::UnboundedReceiver<ResumePreviewOutcome>,
    pub resume_worker: ResumeScanWorker,
    #[cfg(test)]
    pub resume_scan_hooks: Option<Arc<dyn ResumeScanTestHooks>>,
}

impl SessionRuntime {
    pub(super) fn configured_permission(&self) -> PermissionMode {
        PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        )
    }

    pub(super) fn permission_limited(&self) -> bool {
        let configured = self.configured_permission();
        self.effective_permission
            .sessions
            .get(&self.effective_permission.root_session_id)
            .filter(|entry| entry.workspace == self.effective_permission.root_workspace)
            .is_some_and(|entry| configured != configured.effective_for_trust(entry.trust))
    }

    fn record_root_permission_state(
        &mut self,
        configured: PermissionMode,
        effective: PermissionMode,
        trust: WorkspaceTrust,
        view: &mut dyn SessionView,
        rebind_view: bool,
    ) {
        let sid = self.handle.session_id();
        let ws = self.handle.workspace().cloned();
        if self.effective_permission.root_session_id != sid
            || self.effective_permission.root_workspace != ws
        {
            self.effective_permission.sessions.clear();
            self.effective_permission.root_session_id = sid.clone();
            self.effective_permission.root_workspace = ws.clone();
        }
        self.effective_permission.sessions.insert(
            sid.clone(),
            EffectiveSessionPermission {
                workspace: ws.clone(),
                configured,
                effective,
                trust,
            },
        );
        if rebind_view {
            view.bind_permission_session(&sid, ws.as_ref());
        }
        let active_is_root = view
            .permission_view_session_id()
            .is_none_or(|active| active == sid);
        if active_is_root {
            let (bypass, accept_edits, auto_approve) = effective.flags();
            view.set_permission_mode(bypass, accept_edits, auto_approve);
        }
    }

    pub(crate) async fn bind_and_sync_effective_permission(
        &mut self,
        view: &mut dyn SessionView,
    ) -> (bool, bool, bool) {
        let (_, _, trust) = self.handle.refresh_effective_permission_mode().await;
        let configured = PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        );
        let effective = configured.effective_for_trust(trust);
        self.record_root_permission_state(configured, effective, trust, view, true);
        effective.flags()
    }

    pub(crate) async fn refresh_and_sync_effective_permission(
        &mut self,
        view: &mut dyn SessionView,
    ) -> ((bool, bool, bool), WorkspaceTrust) {
        let (_, _, trust) = self.handle.refresh_effective_permission_mode().await;
        let configured = PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        );
        let effective = configured.effective_for_trust(trust);
        self.record_root_permission_state(configured, effective, trust, view, false);
        (effective.flags(), trust)
    }

    pub(crate) fn sync_effective_permission_view(
        &mut self,
        view: &mut dyn SessionView,
    ) -> (bool, bool, bool) {
        let configured = PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        );
        let root_sid = self.effective_permission.root_session_id.clone();
        let trust = if !root_sid.is_empty() {
            self.effective_permission
                .sessions
                .get(&root_sid)
                .filter(|entry| entry.workspace == self.effective_permission.root_workspace)
                .map(|entry| entry.trust)
                .unwrap_or(WorkspaceTrust::Trusted)
        } else {
            WorkspaceTrust::Trusted
        };
        let effective = configured.effective_for_trust(trust);
        if !root_sid.is_empty() {
            self.effective_permission.sessions.insert(
                root_sid.clone(),
                EffectiveSessionPermission {
                    workspace: self.effective_permission.root_workspace.clone(),
                    configured,
                    effective,
                    trust,
                },
            );
        }
        let active_is_root = root_sid.is_empty()
            || view
                .permission_view_session_id()
                .is_none_or(|active| active == root_sid);
        if active_is_root {
            let (bypass, accept_edits, auto_approve) = effective.flags();
            view.set_permission_mode(bypass, accept_edits, auto_approve);
        }
        effective.flags()
    }

    pub(crate) fn apply_effective_permission_event(
        &mut self,
        event: &SessionEvent,
        view: &mut dyn SessionView,
    ) {
        match event {
            SessionEvent::EffectivePermissionModeChanged {
                executor_session_id,
                workspace,
                configured_mode,
                effective_mode,
                trust,
            } => {
                if !self.effective_permission.root_session_id.is_empty()
                    && executor_session_id != &self.effective_permission.root_session_id
                {
                    return;
                }
                if &self.effective_permission.root_workspace != workspace
                    && !self.effective_permission.root_session_id.is_empty()
                {
                    return;
                }
                self.effective_permission.sessions.insert(
                    executor_session_id.clone(),
                    EffectiveSessionPermission {
                        workspace: workspace.clone(),
                        configured: *configured_mode,
                        effective: *effective_mode,
                        trust: *trust,
                    },
                );
                let active_matches = view
                    .permission_view_session_id()
                    .is_none_or(|active| active == *executor_session_id);
                if active_matches {
                    let (bypass, accept_edits, auto_approve) = effective_mode.flags();
                    view.set_permission_mode(bypass, accept_edits, auto_approve);
                }
            }
            SessionEvent::SubagentTranscript {
                correlation, event, ..
            } => {
                if let SessionEvent::EffectivePermissionModeChanged {
                    executor_session_id,
                    workspace,
                    configured_mode,
                    effective_mode,
                    trust,
                } = event.as_ref()
                {
                    let root_matches = self.effective_permission.root_session_id.is_empty()
                        || correlation.root_session_id == self.effective_permission.root_session_id;
                    let session_matches = correlation.session_id.is_empty()
                        || correlation.session_id == *executor_session_id;
                    if !root_matches || !session_matches {
                        return;
                    }
                    if self
                        .effective_permission
                        .sessions
                        .get(executor_session_id)
                        .is_some_and(|existing| &existing.workspace != workspace)
                    {
                        return;
                    }
                    self.effective_permission.sessions.insert(
                        executor_session_id.clone(),
                        EffectiveSessionPermission {
                            workspace: workspace.clone(),
                            configured: *configured_mode,
                            effective: *effective_mode,
                            trust: *trust,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    pub(crate) fn set_guidance_editing_prompt(&mut self, id: Option<uuid::Uuid>) {
        self.guidance_editing_prompt = id;
        let synced = id.filter(|pid| self.permission.presented_prompt() == Some(*pid));
        self.permission.set_guidance_prompt(synced);
    }

    #[cfg(test)]
    pub(crate) fn set_resume_scan_test_hooks(
        &mut self,
        hooks: Option<Arc<dyn ResumeScanTestHooks>>,
    ) {
        self.resume_scan_hooks = hooks;
    }

    #[cfg(test)]
    pub(crate) async fn finish_route_receipt_for_test(&mut self, view: &mut dyn SessionView) {
        if let Some(mut pending) = self.route_receipt.take() {
            let res = (&mut pending.rx).await;
            view.set_ui_operation(None);
            let committed = if matches!(res, Ok(Ok(shell::RouteChange::Changed))) {
                self.handle.config_snapshot().await.ok()
            } else {
                None
            };
            super::overlay_build::finish_route_receipt(
                pending,
                res,
                &self.catalog,
                &self.route_memory,
                &mut self.status,
                &mut self.images_omitted_noted,
                view,
                committed.as_ref(),
                None,
            );
        }
    }

    pub(crate) fn begin_resume_scan_generation(&mut self) -> u64 {
        self.resume_overlay_active = false;
        self.resume_worker.cancel();
        self.resume_scan_generation = self.resume_scan_generation.saturating_add(1).max(1);
        let gen_id = self.resume_scan_generation;
        self.resume_scanned_paths.clear();
        while self.resume_scan_rx.try_recv().is_ok() {}
        while self.resume_preview_rx.try_recv().is_ok() {}
        self.resume_worker.set_active_generation(gen_id);
        gen_id
    }

    pub(crate) fn submit_resume_scan(
        &mut self,
        generation: u64,
        session_dir: PathBuf,
        current_session: PathBuf,
    ) {
        self.resume_worker.set_active_generation(generation);
        self.resume_worker.submit(ResumeScanJob {
            generation,
            session_dir,
            current_session,
            #[cfg(test)]
            hooks: self.resume_scan_hooks.clone(),
        });
    }

    pub(crate) fn cancel_resume_scan(&mut self) {
        self.resume_overlay_active = false;
        self.resume_scan_generation = self.resume_scan_generation.saturating_add(1);
        self.resume_scanned_paths.clear();
        self.resume_worker.cancel();
        while self.resume_scan_rx.try_recv().is_ok() {}
        while self.resume_preview_rx.try_recv().is_ok() {}
    }

    pub(crate) fn sync_resume_overlay_open(&mut self, view: &dyn SessionView) {
        if self.resume_overlay_active && !view.overlay_open(OverlayKind::Resume) {
            self.cancel_resume_scan();
        }
    }

    pub(crate) fn rescan_resume_picker(&mut self, view: &mut dyn SessionView) {
        let overlay_open = view.overlay_open(OverlayKind::Resume);
        if view.hosts_overlays() && !overlay_open {
            self.cancel_resume_scan();
            return;
        }
        let current = self.handle.session_path();
        let gen_id = self.begin_resume_scan_generation();
        self.resume_overlay_active = overlay_open;
        let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
            ResumeOverlayUpdate::Reset {
                generation: gen_id,
                scanning: true,
                entries: Vec::new(),
            },
        )));
        if let Some(dir) = current.parent() {
            self.submit_resume_scan(gen_id, dir.to_path_buf(), current);
        } else {
            self.handle_resume_scan_event(
                ResumeScanWorkerEvent {
                    update: ResumeScanUpdate {
                        generation: gen_id,
                        status: ResumeScanStatus::DirectoryError("no session directory".into()),
                    },
                    recovery_error: None,
                    entry_paths: Vec::new(),
                },
                view,
            );
        }
    }

    pub(crate) fn handle_resume_scan_event(
        &mut self,
        ev: ResumeScanWorkerEvent,
        view: &mut dyn SessionView,
    ) {
        self.sync_resume_overlay_open(view);
        if ev.update.generation != self.resume_scan_generation {
            return;
        }
        for (id, path) in ev.entry_paths {
            self.resume_scanned_paths.insert(id, path);
        }
        let unreadable = match &ev.update.status {
            ResumeScanStatus::Finished { unreadable } => Some(*unreadable),
            _ => None,
        };
        let dir_err = match &ev.update.status {
            ResumeScanStatus::DirectoryError(err) => Some(err.clone()),
            _ => None,
        };
        let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
            ResumeOverlayUpdate::Scan(ev.update),
        )));
        if let Some(unreadable) = unreadable {
            report_unreadable_picker_sessions(view, unreadable);
        }
        if let Some(err) = dir_err {
            session_operation_error(view, &format!("Cannot read session history: {err}"));
        }
        if let Some(err) = ev.recovery_error {
            session_operation_error(view, &err);
        }
    }

    pub(crate) fn handle_resume_preview_event(
        &mut self,
        ev: ResumePreviewOutcome,
        view: &mut dyn SessionView,
    ) {
        self.sync_resume_overlay_open(view);
        if ev.request.generation != self.resume_scan_generation {
            return;
        }
        let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(
            ResumeOverlayUpdate::Preview {
                request: ev.request,
                result: ev.result,
            },
        )));
    }

    pub(crate) fn start_resume_preview(&mut self, request: ResumePreviewRequest) {
        if request.generation != self.resume_scan_generation {
            return;
        }
        let resolved = self
            .resume_scanned_paths
            .get(&request.session_id)
            .cloned()
            .or_else(|| {
                if uuid::Uuid::parse_str(&request.session_id).is_ok() {
                    self.handle
                        .session_path()
                        .parent()
                        .map(|dir| dir.join(format!("{}.jsonl", request.session_id)))
                        .filter(|path| path.is_file())
                } else {
                    None
                }
            });
        let Some(path) = resolved else {
            let _ = self.resume_preview_tx.send(ResumePreviewOutcome {
                request,
                result: Err("Could not load transcript preview".into()),
            });
            return;
        };
        let tx = self.resume_preview_tx.clone();
        #[cfg(test)]
        let hooks = self.resume_scan_hooks.clone();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(hooks) = hooks.as_ref() {
                hooks.on_before_preview(&request, &path);
            }
            let result = chat::transcript_preview_from_tail(&path).map_err(|err| err.to_string());
            let _ = tx.send(ResumePreviewOutcome { request, result });
        });
    }

    pub(crate) fn publish_presented_permission(&self, view: &dyn crate::ui::SessionView) {
        let id = self
            .active_ask
            .as_ref()
            .filter(|ask| !ask.reply.is_closed() && view.permission_presented())
            .map(|ask| ask.prompt_id);
        self.permission.set_presented_prompt(id);
        self.permission
            .set_guidance_prompt(id.filter(|pid| self.guidance_editing_prompt == Some(*pid)));
    }

    pub(crate) fn sync_status_from_live(&mut self) {
        let live = self
            .route_memory
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if live.model_id.is_empty() {
            return;
        }
        let unnamed = live.route_name.is_empty();
        self.status.route_name = if unnamed {
            "default".to_string()
        } else {
            live.route_name.clone()
        };
        self.status.model_id = live.model_id.clone();
        self.status.model = model_status_label(
            &self.status.model_id,
            &self.status.route_name,
            available_provider_count(&self.catalog),
        );
        self.status.reasoning = live.reasoning;
        if !self.status.reasoning {
            self.status.effort_auto = false;
        }
        self.status.thinking = live.startup_thinking;
        self.status.thinking_map = live.thinking_map;
        self.status.accepts_images = live.endpoint.accepts_images;
        self.status.prompt_cache_enabled = live.endpoint.prompt_cache.enabled;
        self.status.max_completion_tokens = live.endpoint.max_completion_tokens;
        if !live.endpoint.base_url.is_empty() {
            self.status.base_url = live.endpoint.base_url;
        }
    }

    pub(crate) fn apply_committed_windows(&mut self, snapshot: &shell::CommittedConfig) {
        self.status.context_window = snapshot.known_context_window();
        self.status.max_completion_tokens = snapshot.max_output;
    }

    pub(crate) async fn sync_status_from_committed(&mut self) {
        self.sync_status_from_live();
        if let Ok(snapshot) = self.handle.config_snapshot().await {
            self.apply_committed_windows(&snapshot);
        }
    }

    pub(crate) fn seed_completed_tasks(&mut self, items: &[ConversationItem]) {
        for item in items {
            if let ConversationItem::BackgroundTaskNotice(notice) = item {
                for entry in &notice.entries {
                    self.reported_completed_tasks.insert(entry.task_id.clone());
                }
            }
        }
        if let Some(tasks) = self.handle.tasks() {
            for snapshot in tasks.snapshots() {
                if !snapshot.status.is_running() {
                    self.reported_completed_tasks.insert(snapshot.id);
                }
            }
        }
    }

    pub(crate) fn present_worktrees(
        &mut self,
        view: &mut dyn SessionView,
        revision: Option<u64>,
        lines: Vec<crate::ui::WorktreeRow>,
    ) {
        if revision.is_some() && revision == view.worktree_revision() {
            view.overlay(OverlayCommand::Open(crate::ui::OverlayOpen::Worktrees {
                lines,
            }));
        } else {
            self.deferred_worktrees = Some(DeferredWorktrees {
                lines,
                at: std::time::Instant::now(),
            });
            view.background_notice("Worktrees ready · /worktree to view");
        }
    }

    pub(crate) fn flush_due_task_completions(&mut self, view: &mut dyn SessionView) {
        if let Some(batch) = self
            .task_completions
            .take_if(|batch| tokio::time::Instant::now() >= batch.deadline)
        {
            view.background_notice(&batch.message());
        }
    }

    pub(crate) fn apply_task_event(&mut self, event: &SessionEvent, view: &mut dyn SessionView) {
        let (event, subagent) = match event {
            SessionEvent::SubagentTranscript {
                correlation, event, ..
            } => (event.as_ref(), Some(correlation)),
            event => (event, None),
        };
        if let SessionEvent::TaskCompleted {
            session_id,
            task_id,
            label,
            termination,
            output_drain_incomplete,
            cleanup_unconfirmed,
            log_availability,
            ..
        } = event
        {
            let is_err = *cleanup_unconfirmed
                || *output_drain_incomplete
                || matches!(
                    termination,
                    tools::TerminationReason::TimedOut
                        | tools::TerminationReason::Signaled(_)
                        | tools::TerminationReason::WaitError(_)
                )
                || matches!(termination, tools::TerminationReason::Exited(code) if *code != 0)
                || matches!(
                    log_availability,
                    tools::LogAvailability::Evicted | tools::LogAvailability::Incomplete(_)
                );
            // Keep root replay keys unchanged. A mirrored task belongs to its own session.
            let key = if let Some(owner) = subagent {
                if !is_err || owner.session_id != *session_id || !view.shows_subagent_tasks(owner) {
                    return;
                }
                format!("child:{session_id}:{task_id}")
            } else {
                task_id.clone()
            };
            if self.reported_completed_tasks.insert(key) {
                if view.hosts_overlays() && !is_err {
                    match termination {
                        tools::TerminationReason::Exited(0) => {
                            self.flush_due_task_completions(view);
                            let batch =
                                self.task_completions
                                    .get_or_insert_with(|| TaskCompletions {
                                        deadline: tokio::time::Instant::now()
                                            + std::time::Duration::from_millis(350),
                                        label: if label.trim().is_empty() {
                                            task_id.clone()
                                        } else {
                                            label.clone()
                                        },
                                        count: 0,
                                    });
                            batch.count += 1;
                            return;
                        }
                        tools::TerminationReason::UserStopped => {
                            super::overlay_build::ephemeral_info(
                                view,
                                &format!("Task stopped · {label}"),
                                crate::tui::ToastKind::Info,
                            );
                            return;
                        }
                        _ => {}
                    }
                }
                let status = format_task_status(
                    termination,
                    *output_drain_incomplete,
                    *cleanup_unconfirmed,
                    log_availability,
                );
                let msg = format!("background task {task_id} ({label}): {status}");
                if is_err {
                    let summary = if label.trim().is_empty() {
                        status
                    } else {
                        format!("{status} · {label}")
                    };
                    let exit_code = match termination {
                        tools::TerminationReason::Exited(code) => Some(*code),
                        _ => None,
                    };
                    view.background_task_error(&msg, &summary, exit_code, subagent);
                } else {
                    view.system(&msg, SystemKind::Info);
                }
            }
        }
    }

    /// Unlike the tree overlay, the rail never consumes mirrored child lifecycle events.
    pub(crate) fn owns_rail_task_event(&self, event: &SessionEvent) -> bool {
        matches!(event,
            SessionEvent::TaskStarted { session_id, .. } | SessionEvent::TaskCompleted { session_id, .. }
            if session_id == &self.handle.session_id())
    }

    pub(crate) async fn apply_task_lifecycle_event(
        &mut self,
        event: &SessionEvent,
        view: &mut dyn SessionView,
    ) {
        self.apply_task_event(event, view);
        let is_task_lifecycle = matches!(
            event,
            SessionEvent::TaskStarted { .. } | SessionEvent::TaskCompleted { .. }
        ) || matches!(
            event,
            SessionEvent::SubagentTranscript { event: inner, .. }
                if matches!(
                    inner.as_ref(),
                    SessionEvent::TaskStarted { .. } | SessionEvent::TaskCompleted { .. }
                )
        );
        if is_task_lifecycle && view.overlay_open(OverlayKind::Tasks) {
            match self.handle.list_tree_tasks().await {
                Ok(tasks) => {
                    self.task_refresh_error = None;
                    let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Tasks { tasks }));
                }
                Err(err) => {
                    let err = err.to_string();
                    if self.task_refresh_error.as_ref() != Some(&err) {
                        session_operation_error(
                            view,
                            &format!("failed to refresh background tasks: {err}"),
                        );
                        self.task_refresh_error = Some(err);
                    }
                }
            }
        }
    }
}

fn format_task_status(
    termination: &tools::TerminationReason,
    output_drain_incomplete: bool,
    cleanup_unconfirmed: bool,
    log_availability: &tools::LogAvailability,
) -> String {
    let status_str = if cleanup_unconfirmed {
        "cleanup unconfirmed".to_string()
    } else {
        match termination {
            tools::TerminationReason::Exited(0) => "completed (exit 0)".to_string(),
            tools::TerminationReason::Exited(code) => format!("failed (exit {code})"),
            tools::TerminationReason::Signaled(sig) => format!("failed (signal {sig})"),
            tools::TerminationReason::TimedOut => "timed out".to_string(),
            tools::TerminationReason::UserStopped => "stopped by user".to_string(),
            tools::TerminationReason::ModelStopped => "stopped by model".to_string(),
            tools::TerminationReason::SessionClosed => "session closed".to_string(),
            tools::TerminationReason::InterruptedOnRestart => "interrupted on restart".to_string(),
            tools::TerminationReason::WaitError(err) => format!("wait error: {err}"),
            tools::TerminationReason::Unknown => "unknown".to_string(),
        }
    };
    let mut qualifiers = String::new();
    if output_drain_incomplete {
        qualifiers.push_str(" [drain incomplete]");
    }
    match log_availability {
        tools::LogAvailability::Incomplete(reason) => {
            qualifiers.push_str(&format!(" [log incomplete: {reason}]"));
        }
        tools::LogAvailability::Evicted => {
            qualifiers.push_str(" [log evicted]");
        }
        tools::LogAvailability::Unavailable => {
            qualifiers.push_str(" [log unavailable]");
        }
        tools::LogAvailability::Available => {}
    }
    format!("{status_str}{qualifiers}")
}

/// Paint the status bar from the live model id. One provider stays a bare id.
pub(crate) fn publish_model_footer(
    view: &mut dyn SessionView,
    status: &StatusSnapshot,
    catalog: &ProviderCatalog,
) {
    let thinking = if status.reasoning && status.effort_auto {
        Some("auto")
    } else {
        status.thinking.map(|level| level.as_str())
    };
    view.set_model_footer(
        &status.model_id,
        &status.route_name,
        available_provider_count(catalog),
        thinking,
    );
}
