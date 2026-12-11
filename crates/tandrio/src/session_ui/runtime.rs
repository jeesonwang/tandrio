use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex};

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
    RunEditCards, ShowTimestamps, ThemePreference,
};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::settings_menu::StartupWrite;
use crate::tui::{model_status_label, SystemKind};
use crate::ui::{OverlayCommand, OverlayKind, OverlayRefresh, PromptQueueView, SessionView};

use super::restore::RestoreCapture;
use super::session_ops::{SessionFactory, SessionReplacePhase};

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
    pub(crate) prompt_cache_enabled: bool,
    pub(crate) context_window: u64,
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
    /// Startup `--api` / `--base-url` / env overrides reapplied on `/model` reload.
    pub endpoint_inputs: ProcessEndpointInputs,
    pub small_model: SmallModelRoute,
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
                    small_model,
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
            small_model,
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
    pub guidance_editing_prompt: Option<uuid::Uuid>,
    pub cancel_wait: Option<CancelWait>,
    pub compact_rx: Option<oneshot::Receiver<Result<bool, String>>>,
    pub rewind_rx: Option<oneshot::Receiver<RewindReport>>,
    pub mcp_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub mcp_cache: Vec<McpServerInfo>,
    pub skills_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skill_toggle_rx: Option<oneshot::Receiver<Result<(), String>>>,
    pub skills_cache: Vec<SkillInfo>,
    pub reload_rx: Option<oneshot::Receiver<Result<String, String>>>,
    pub delete_rx: Option<oneshot::Receiver<Result<(), shell::DeleteError>>>,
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
    pub reported_completed_tasks: HashSet<String>,
    pub startup_model: String,
    pub startup_choices: Vec<String>,
    pub startup_writes: Vec<StartupWrite>,
    pub images_omitted_noted: bool,
    pub theme: ThemePreference,
    pub run_edit: RunEditCards,
    pub show_timestamps: ShowTimestamps,
    pub live_auto_compact_threshold: Arc<AtomicU8>,
    pub route_memory: RouteMemory,
    pub effective_permission: PermissionModeViewState,
    pub in_flight_subagent_cancels: HashSet<(String, Option<String>)>,
    pub in_flight_subagent_submits: HashSet<(String, u64)>,
    pub subagent_submit_tx: mpsc::UnboundedSender<SubagentSubmitResult>,
    pub subagent_submit_rx: mpsc::UnboundedReceiver<SubagentSubmitResult>,
    pub subagent_cancel_tx: mpsc::UnboundedSender<SubagentCancelResult>,
    pub subagent_cancel_rx: mpsc::UnboundedReceiver<SubagentCancelResult>,
}

impl SessionRuntime {
    pub(crate) fn effective_permission_flags_for_status(&self) -> (bool, bool, bool) {
        let configured = PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        );
        let root_sid = &self.effective_permission.root_session_id;
        if !root_sid.is_empty() {
            if let Some(entry) = self.effective_permission.sessions.get(root_sid) {
                if entry.workspace == self.effective_permission.root_workspace {
                    return configured.effective_for_trust(entry.trust).flags();
                }
            }
        }
        configured.flags()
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
        if live.endpoint.context_window > 0 {
            self.status.context_window = live.endpoint.context_window;
        }
        if !live.endpoint.base_url.is_empty() {
            self.status.base_url = live.endpoint.base_url;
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

    pub(crate) fn apply_task_event(&mut self, event: &SessionEvent, view: &mut dyn SessionView) {
        if let SessionEvent::TaskCompleted {
            task_id,
            label,
            termination,
            output_drain_incomplete,
            cleanup_unconfirmed,
            log_availability,
            ..
        } = event
        {
            if self.reported_completed_tasks.insert(task_id.clone()) {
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
                let kind = if is_err {
                    SystemKind::Error
                } else {
                    SystemKind::Info
                };
                let msg = format_task_completion_line(
                    task_id,
                    label,
                    termination,
                    *output_drain_incomplete,
                    *cleanup_unconfirmed,
                    log_availability,
                );
                view.system(&msg, kind);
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
                    let _ = view.overlay(OverlayCommand::Refresh(OverlayRefresh::Tasks { tasks }));
                }
                Err(err) => view.system(
                    &format!("failed to refresh background tasks: {err}"),
                    SystemKind::Error,
                ),
            }
        }
    }
}

pub(crate) fn format_task_completion_line(
    task_id: &str,
    label: &str,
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
    format!("background task {task_id} ({label}): {status_str}{qualifiers}")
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
