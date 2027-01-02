use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(any(test, feature = "test-support"))]
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent::PromptProfile;
use mcp::McpServerConfig;
use protocol::{AuthScheme, ImageSpan, InvocationOutcome};
use skills::SkillCatalog;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use super::background_finish::BackgroundTurnState;
use super::background_finish::{
    evaluate, BackgroundAnswer, BackgroundCheck, CheckCause, CheckDecision, CommitAnswer,
    EndTicket, Evidence, InputClaim, InputProbe, InputState, InputTicket, ReportChannel,
    TaskAction, TaskCheckSnapshot, TurnLimits,
};
use super::client_prompt::ClientSubmission;
use super::commands::{
    merge_pending_transition, FollowUpRoute, GuidanceHandoff, HostSubagentSkillMeta, MentionSource,
    PendingTurnTransition, RestoredQueueItem, SteerLease, SteerPayload, SteerResolveReason,
    TurnKey,
};
use super::compact::{
    compact_chat, format_unconfirmed, CompactFailKind, CompactOutcome, CompactReason,
    SessionOperationGuard,
};
use super::events::{PreparedSessionEvent, SessionSendError, StopCause};
use super::rewind_cmd::run_rewind;
use super::route_bind::{
    bind_recorded_route, clamp_retained_thinking, in_effect_endpoint, last_route,
    memory_from_parts, publish_effort_level, publish_in_effect, publish_live,
    thinking_for_snapshot, RouteBind, RouteMemoryState,
};
use super::steer::{await_inject_pause, InjectPausePoint};
#[cfg(any(test, feature = "test-support"))]
use super::steer::{await_inject_pause_slot, has_inject_pause};
use super::turn::{spawn_turn_supervisor, CoreTurnPhase, TurnCancel, TurnFinished, TurnStart};
#[cfg(any(test, feature = "test-support"))]
use super::{ActorTestHooks, SubagentAcceptSendHold};
use super::{AgentInboxDrainer, FinalizedTurn, FrozenTurn, InboxProbe};
use super::{
    ExtensionOperationKind, ExtensionServerStatus, ForkSnapshot, LiveRouteConfig, QueuedKind,
    QueuedPromptView, RewindReport, RouteCatalogOrigins, RouteConfigSnapshot, RouteOriginBinding,
    RouteSnapshot, RunningTurn, SessionCommand, SessionEvent, SessionHub, SessionOperation,
    SessionStopHook, TurnCtx, TurnOutcome, TurnRequest,
};
#[cfg(test)]
use super::{ShutdownTestHold, TurnTestHooks};
use crate::subagents::{
    default_child_role, definition_fingerprint, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    CredentialRef, PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings,
    PersistedSessionPolicy, ProviderOrigin, SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};

#[path = "handoff_notice.rs"]
pub(super) mod handoff_notice;
#[path = "wake.rs"]
mod wake;

pub(super) const EXTENSION_BUSY: &str = "busy";

#[cfg(any(test, feature = "test-support"))]
async fn read_model_context_usage_snapshot(
    chat: &chat::ChatStateHandle,
    hold: Option<super::ContextSnapshotReadHold>,
) -> chat::ChatResult<(chat::HistorySnapshot, chat::TokenLedger)> {
    let mut snapshot = Box::pin(chat.model_context_usage_snapshot());
    let Some(hold) = hold else {
        return snapshot.await;
    };
    let first_poll = std::future::poll_fn(|cx| match snapshot.as_mut().poll(cx) {
        std::task::Poll::Ready(result) => std::task::Poll::Ready(Some(result)),
        std::task::Poll::Pending => {
            hold.started.notify_one();
            std::task::Poll::Ready(None)
        }
    })
    .await;
    match first_poll {
        Some(result) => result,
        None => {
            hold.release.notified().await;
            snapshot.await
        }
    }
}

fn apply_permission_mode(permission: &dyn tools::PermissionHandle, mode: super::PermissionMode) {
    match mode {
        super::PermissionMode::Bypass => {
            permission.set_bypass(true);
            permission.set_accept_edits(false);
            permission.set_auto_approve(false);
        }
        super::PermissionMode::Auto => {
            permission.set_auto_approve(true);
            permission.set_bypass(false);
            permission.set_accept_edits(false);
        }
        super::PermissionMode::AcceptEdits => {
            permission.set_accept_edits(true);
            permission.set_bypass(false);
            permission.set_auto_approve(false);
        }
        super::PermissionMode::Default => {
            permission.set_bypass(false);
            permission.set_accept_edits(false);
            permission.set_auto_approve(false);
        }
    }
}

struct ClientSkillRequest {
    prompt_id: String,
    name: String,
    args: String,
    original_input: String,
    image_spans: Vec<ImageSpan>,
    client_submission: ClientSubmission,
    accepted_to: oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>,
    respond_to: oneshot::Sender<TurnOutcome>,
}

struct PromptRequest {
    prompt_id: String,
    text: String,
    image_spans: Vec<ImageSpan>,
    route: FollowUpRoute,
    respond_to: oneshot::Sender<TurnOutcome>,
    accepted_to: Option<oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>>,
    client_submission: Option<ClientSubmission>,
    start_if_idle: bool,
}

enum QueueEditMode {
    Preserve { drain: bool },
    Deferred,
}

impl QueuedPrompt {
    fn injectable(&self, key: &TurnKey, hold: Option<&str>) -> bool {
        self.client_submission.is_none()
            && self.inject_target.as_ref() == Some(key)
            && self.lease_id.is_none()
            && hold != Some(self.prompt_id.as_str())
    }
}

fn with_inbox(
    drainer: &Option<Arc<dyn AgentInboxDrainer>>,
    key: &TurnKey,
    mut visit: impl FnMut(InboxProbe),
) {
    if let Some(d) = drainer {
        d.with_turn_input(&key.prompt_id, &mut visit);
    } else {
        visit(InboxProbe {
            owner: "/root".into(),
            ..Default::default()
        });
    }
}

fn inbox_probe(ctx: &TurnCtx, key: &TurnKey) -> Option<InboxProbe> {
    let mut probe = None;
    with_inbox(&ctx.inbox_drainer, key, |p| probe = Some(p));
    probe
}

pub(crate) fn quarantine_warning(count: usize, session: &str) -> SessionEvent {
    let noun = if count == 1 { "task" } else { "tasks" };
    SessionEvent::Notice {
        text: format!(
            "{session} quarantined {count} background {noun} of unknown origin. \
             Quarantined tasks may still be running and are excluded from verification for this turn. \
             Check /tasks for details."
        ),
    }
}

fn background_verification_error(reason: protocol::BackgroundReportReason) -> String {
    use protocol::BackgroundReportReason::*;

    let detail = match reason {
        ReminderLimit => "The historical reminder limit was reached.",
        MissingReport => "No new report was provided after reassessment.",
        MaxTurns => "The step limit for this turn was reached.",
        Stationarity => "The limit for repeated tool calls was reached.",
        ContextLimit => "Not enough space remains in the context window.",
        DeliveryError => "Task results could not be delivered.",
    };
    format!("Background task verification incomplete. {detail}")
}

pub(super) fn notify_quarantined_tasks(ctx: &TurnCtx) {
    let count = ctx.tasks_coordinator.lock().unwrap().quarantined_count();
    if count == 0
        || ctx
            .inbox_drainer
            .as_ref()
            .is_some_and(|d| d.forward_quarantine_warning(count))
    {
        return;
    }
    let path = ctx
        .inbox_drainer
        .as_ref()
        .and_then(|d| d.background_owner_path());
    let _ = ctx.events.send(quarantine_warning(
        count,
        path.as_deref().unwrap_or("/root"),
    ));
}

fn task_cut(ctx: &TurnCtx) -> (u64, TaskCheckSnapshot, super::tasks::CheckVersion) {
    let c = ctx
        .tasks_coordinator
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (revision, owner, records) = ctx.bridge.tasks.versioned_records();
    (
        revision,
        c.check_snapshot(owner.as_deref(), &records),
        c.check_version(owner.as_deref(), &records),
    )
}

struct QueuedPrompt {
    prompt_id: String,
    request: TurnRequest,
    respond_to: oneshot::Sender<TurnOutcome>,
    inject_target: Option<TurnKey>,
    lease_id: Option<u64>,
    client_submission: Option<ClientSubmission>,
    accepted_to: Option<oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>>,
    persisted_prompt_index: Option<u64>,
    /// Insert the client user and echo it, but do not start a sampler.
    local_only: bool,
    /// After the local echo, keep a persisted prompt queued until `local_hold` drops.
    release_to_turn: bool,
    execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    strict_steer: bool,
    skill: Option<HostSubagentSkillMeta>,
    /// Synthetic follow-up guidance prompt queued when approval selects `c`.
    is_approval_guidance: bool,
}

#[derive(Default)]
struct SubagentTurnOpts {
    execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    skill: Option<HostSubagentSkillMeta>,
}

struct ActiveSteerLease {
    target: TurnKey,
    prepared: Vec<super::events::PreparedSessionEvent>,
    _funding: Option<protocol::ContentReservation>,
}

struct CancelEpisode {
    quiet: bool,
    drained: bool,
    restore: Vec<RestoredQueueItem>,
}

enum LocalFinish {
    Pending(CancellationToken),
    Published,
}

struct InFlightExtension {
    operation_id: String,
    epoch: u64,
    generation: u64,
    kind: ExtensionOperationKind,
    cancel: CancellationToken,
    join: JoinHandle<()>,
    respond_to: Option<oneshot::Sender<Result<(), String>>>,
}

struct InFlightSkillsReload {
    operation_id: String,
    epoch: u64,
    scanned_epoch: u64,
    cancel: CancellationToken,
    respond_to: oneshot::Sender<Result<(), String>>,
    pending_result: Option<Result<Arc<SkillCatalog>, String>>,
}

struct InFlightResourcesReload {
    operation_id: String,
    epoch: u64,
    cancel: CancellationToken,
    cancelled_keep_queue: bool,
    respond_to: oneshot::Sender<Result<String, String>>,
    deferred_fork_snapshots: Vec<oneshot::Sender<Result<ForkSnapshot, String>>>,
}

pub(crate) struct SessionActor {
    // Prompt profile owned by this session.
    profile: PromptProfile,
    // Shared context used to execute conversation turns.
    pub(super) turn_ctx: TurnCtx,
    // The turn currently running, if any.
    pub(super) running: Option<RunningTurn>,
    // Prompts submitted while a turn is already running.
    queued: VecDeque<QueuedPrompt>,
    queue_funding: Option<super::events::QueueFunding>,
    last_queue_state: Option<(SessionEvent, protocol::ContentReservation)>,
    config_queue: VecDeque<super::config_commit::PendingConfig>,
    pub(super) config_revision: u64,
    committing_prompt: Option<String>,
    config_durability_error: Option<String>,
    // When Some, skip drip-feed until this queued id is saved, aborted, or dropped.
    input_version: u64,
    pending_checks: VecDeque<SessionCommand>,
    queue_edit_hold: Option<String>,
    // Open from a drop_queue cancel until its oneshots are sent. Presence is the cutoff.
    cancel_episode: Option<CancelEpisode>,
    // Receives commands sent to the session actor.
    pub(super) mailbox: mpsc::UnboundedReceiver<SessionCommand>,
    // Pulled from the mailbox while a cancel ack is still unsent. Run after that ack.
    pub(super) deferred: VecDeque<SessionCommand>,
    // Sends commands back to this actor (extension completion).
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    // Sends notifications when a turn supervisor finishes.
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    // Receives turn completion notifications from supervisors.
    finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
    epoch: u64,
    extension_op: Option<InFlightExtension>,
    skills_reload: Option<InFlightSkillsReload>,
    resources_reload: Option<InFlightResourcesReload>,
    next_turn_generation: u64,
    next_lease_id: u64,
    active_leases: HashMap<u64, ActiveSteerLease>,
    pub(super) delete_reply: Option<oneshot::Sender<Result<(), String>>>,
    exit_after_transition: bool,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    reload_seed: Option<PersistedChildConfig>,
    origins: SubagentOrigins,
    root_wait_bounds: tools::WaitBounds,
    root_max_resident_subagents: usize,
    catalog_provider_origins: BTreeMap<String, ProviderOrigin>,
    startup_provider_origin: Option<ProviderOrigin>,
    live_config: Option<LiveRouteConfig>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) test_hooks: ActorTestHooks,
    hub: SessionHub,
    shutdown_replies: Vec<oneshot::Sender<Result<(), String>>>,
    shutdown_with_report_replies:
        Vec<oneshot::Sender<Result<tools::ShutdownCleanupReport, String>>>,
    shutdown_finished: bool,
    pub(super) client_insert_pending: bool,
    phase: CoreTurnPhase,
    pub(super) holding_release: Option<String>,
    /// True while a nested rewind or manual compaction event loop is active.
    pub(super) nested_operation_active: bool,
    /// Prompt id of a local command that must finish writing before the next sampler starts.
    local_hold: Option<String>,
    local_finish: Option<LocalFinish>,
    #[cfg(feature = "test-local-accepted")]
    local_started_probe: Option<(String, bool)>,
    #[cfg(feature = "test-local-accepted")]
    local_finished_probe: Option<(bool, bool)>,
    #[cfg(feature = "test-local-accepted")]
    local_actor_exit_probe: Option<oneshot::Sender<()>>,
    #[cfg(feature = "test-local-accepted")]
    local_finish_pause: Option<super::commands::LocalFinishPause>,
    /// When the held turn is released, start the queue only if the worker end asked to.
    release_starts_queue: bool,
    /// The explicit SendNow target transfers from the completed transition.
    /// Only that row may bypass an unrelated edit hold at the write barrier.
    pub(super) release_selected: Option<String>,
    released_turns: HashSet<String>,
    /// Pauses automatic queue drain until the next real user prompt.
    waiting_user: bool,
    /// The initial committed window is announced once even when it matches the route.
    pub(super) windows_announced: bool,
    pub(super) last_published_windows: Option<sampler::ModelWindows>,
    pub(super) route_publication_unconfirmed: bool,
    local_teardown_done: bool,
    shutdown_report: Option<Result<tools::ShutdownCleanupReport, String>>,
    pub(super) task_event_rx: mpsc::UnboundedReceiver<tools::TaskLifecycleEvent>,
    pending_wake: Option<wake::Batch>,
    coordinator: Arc<Mutex<super::tasks::SessionTaskCoordinator>>,
    max_turns_exhausted: bool,
    task_turn_ids: HashMap<String, Option<String>>,
    active_turn_for_drop: Option<String>,
    restore_persisted_permission_mode: bool,
    /// Tracks whether `Cancel` already ran during async config persistence in `complete_running_turn`.
    settlement_cancel: Option<bool>,
}

impl SessionActor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        profile: PromptProfile,
        turn_ctx: TurnCtx,
        mailbox: mpsc::UnboundedReceiver<SessionCommand>,
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        finished_tx: mpsc::UnboundedSender<TurnFinished>,
        finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
        mcp_servers: BTreeMap<String, McpServerConfig>,
        reload_seed: Option<PersistedChildConfig>,
        origins: SubagentOrigins,
        hub: SessionHub,
        task_event_rx: mpsc::UnboundedReceiver<tools::TaskLifecycleEvent>,
    ) -> Self {
        let waiting_user = waiting_user_pending(&turn_ctx.chat.path());
        let catalog_provider_origins = origins.providers.clone();
        let startup_provider_origin = turn_ctx
            .startup_route
            .as_ref()
            .and_then(|route| origins.providers.get(&route.route_name).cloned());
        let coordinator = Arc::clone(&turn_ctx.tasks_coordinator);
        let mut actor = Self {
            profile,
            turn_ctx,
            running: None,
            queued: VecDeque::new(),
            queue_funding: None,
            last_queue_state: None,
            config_queue: VecDeque::new(),
            config_revision: 0,
            committing_prompt: None,
            config_durability_error: None,
            input_version: 0,
            pending_checks: Default::default(),
            queue_edit_hold: None,
            cancel_episode: None,
            mailbox,
            deferred: VecDeque::new(),
            cmd_tx,
            finished_tx,
            finished_rx,
            epoch: 1,
            extension_op: None,
            skills_reload: None,
            resources_reload: None,
            next_turn_generation: 1,
            next_lease_id: 1,
            active_leases: HashMap::new(),
            delete_reply: None,
            exit_after_transition: false,
            mcp_servers,
            reload_seed,
            origins,
            root_wait_bounds: tools::WaitBounds::default(),
            root_max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
            catalog_provider_origins,
            startup_provider_origin,
            live_config: None,
            #[cfg(any(test, feature = "test-support"))]
            test_hooks: ActorTestHooks::default(),
            hub,
            shutdown_replies: Vec::new(),
            shutdown_with_report_replies: Vec::new(),
            shutdown_finished: false,
            client_insert_pending: false,
            phase: CoreTurnPhase::Idle,
            holding_release: None,
            nested_operation_active: false,
            release_starts_queue: false,
            release_selected: None,
            released_turns: HashSet::new(),
            waiting_user,
            local_hold: None,
            local_finish: None,
            #[cfg(feature = "test-local-accepted")]
            local_started_probe: None,
            #[cfg(feature = "test-local-accepted")]
            local_finished_probe: None,
            #[cfg(feature = "test-local-accepted")]
            local_actor_exit_probe: None,
            #[cfg(feature = "test-local-accepted")]
            local_finish_pause: None,
            windows_announced: false,
            last_published_windows: None,
            route_publication_unconfirmed: false,
            local_teardown_done: false,
            shutdown_report: None,
            task_event_rx,
            pending_wake: None,
            coordinator,
            max_turns_exhausted: false,
            task_turn_ids: HashMap::new(),
            active_turn_for_drop: None,
            restore_persisted_permission_mode: true,
            settlement_cancel: None,
        };
        actor.prime_initialize();
        actor
    }

    pub(crate) fn with_restore_persisted_permission_mode(mut self, restore: bool) -> Self {
        self.restore_persisted_permission_mode = restore;
        self
    }

    pub(crate) fn with_subagent_tree_config(
        mut self,
        wait_bounds: tools::WaitBounds,
        max_resident_subagents: usize,
    ) -> Self {
        self.root_wait_bounds = wait_bounds;
        self.root_max_resident_subagents = max_resident_subagents;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_test_hooks(mut self, test_hooks: ActorTestHooks) -> Self {
        self.test_hooks = test_hooks;
        self
    }

    fn emit_turn_ended_hook(&self, prompt_id: &str, outcome: &TurnOutcome) {
        if let Some(hook) = self
            .hub
            .turn_ended
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            hook(prompt_id, outcome);
        }
    }

    fn build_task_correlation(
        &self,
        session_id: &str,
        turn_id: Option<String>,
        tool_call_id: Option<String>,
    ) -> Option<super::AgentEventCorrelation> {
        self.turn_ctx.event_correlation.as_ref().map(|base| {
            let mut corr = base.clone();
            corr.session_id = session_id.to_string();
            corr.turn_id = turn_id;
            corr.tool_call_id = tool_call_id;
            corr
        })
    }

    fn forward_task_lifecycle_event(&mut self, event: tools::TaskLifecycleEvent) {
        match event {
            tools::TaskLifecycleEvent::Started(start) => {
                let session_id = start
                    .owner_session_id
                    .unwrap_or_else(|| self.turn_ctx.executor_session_id.clone());
                let turn_id = self
                    .turn_ctx
                    .current_turn_id
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
                    .or_else(|| self.running.as_ref().map(|run| run.prompt_id.clone()));
                self.task_turn_ids.insert(start.id.clone(), turn_id.clone());
                let correlation =
                    self.build_task_correlation(&session_id, turn_id, start.tool_call_id.clone());
                let _ = self.turn_ctx.events.send(SessionEvent::TaskStarted {
                    origin: start.origin,
                    detached: start.detached,
                    session_id,
                    task_id: start.id,
                    tool_call_id: start.tool_call_id,
                    command: task_display_label(&start.command),
                    description: start.description.map(|text| task_display_label(&text)),
                    cwd: start.cwd.map(|text| tools::clamp_display_text(&text, 4096)),
                    started_at_ms: start.started_at_ms,
                    correlation,
                });
            }
            tools::TaskLifecycleEvent::Completed(complete) => {
                let session_id = complete
                    .snapshot
                    .owner_session_id
                    .unwrap_or_else(|| self.turn_ctx.executor_session_id.clone());
                let turn_id = self
                    .task_turn_ids
                    .remove(&complete.id)
                    .flatten()
                    .or_else(|| {
                        self.turn_ctx
                            .current_turn_id
                            .lock()
                            .ok()
                            .and_then(|guard| guard.clone())
                    })
                    .or_else(|| self.running.as_ref().map(|run| run.prompt_id.clone()));
                let correlation = self.build_task_correlation(
                    &session_id,
                    turn_id,
                    complete.snapshot.tool_call_id.clone(),
                );
                let label = task_display_label(
                    complete
                        .snapshot
                        .description
                        .as_deref()
                        .unwrap_or(&complete.snapshot.command),
                );
                let termination = complete
                    .snapshot
                    .termination
                    .unwrap_or(tools::TerminationReason::Unknown);
                let duration_ms = complete
                    .snapshot
                    .finished_at_ms
                    .unwrap_or(complete.snapshot.started_at_ms)
                    .saturating_sub(complete.snapshot.started_at_ms);
                let summary = format!("{label}: {termination:?}");
                let _ = self.turn_ctx.events.send(SessionEvent::TaskCompleted {
                    session_id,
                    task_id: complete.id,
                    tool_call_id: complete.snapshot.tool_call_id,
                    label,
                    duration_ms,
                    termination,
                    output_drain_incomplete: complete.snapshot.output_drain_incomplete,
                    cleanup_unconfirmed: complete.snapshot.cleanup_unconfirmed,
                    log_availability: complete.snapshot.log_availability,
                    summary,
                    correlation,
                });
            }
        }
    }

    pub(super) fn handle_task_event_sync(&mut self, event: tools::TaskLifecycleEvent) {
        self.forward_task_lifecycle_event(event.clone());
        match event {
            tools::TaskLifecycleEvent::Started(start) => {
                let current_prompt_index = self.running.as_ref().and_then(|_run| {
                    self.turn_ctx
                        .change_turn
                        .lock()
                        .unwrap()
                        .parse::<u64>()
                        .ok()
                });
                let in_synthetic_wake = self
                    .running
                    .as_ref()
                    .is_some_and(|run| run.is_synthetic_wake);
                self.coordinator.lock().unwrap().on_task_started(
                    start,
                    current_prompt_index,
                    in_synthetic_wake,
                );
                self.drain_handoff_notices();
            }
            tools::TaskLifecycleEvent::Completed(complete) => {
                self.coordinator
                    .lock()
                    .unwrap()
                    .on_task_completed(*complete);
            }
        }
    }

    pub(super) fn drain_task_events(&mut self) {
        while let Ok(event) = self.task_event_rx.try_recv() {
            self.handle_task_event_sync(event);
        }
        // Also cover a missing Started event or a newly attached sink.
        self.drain_handoff_notices();
    }

    async fn handle_task_event(&mut self, event: tools::TaskLifecycleEvent) {
        self.handle_task_event_sync(event);
        self.maybe_trigger_synthetic_wake().await;
    }

    /// Admission pays for the finite lifecycle already being accepted. A row
    /// can leave the queue once, then its worker closes admission and retires.
    /// A deferred local echo adds one replacement by its `-run` row. Each live
    /// lease has one resolution. Repeated external edits/leases prepare anew.
    fn prepare_queue_change(
        &self,
        extra: Option<(&str, &TurnRequest, bool, bool)>,
        new_lease: bool,
    ) -> Result<Option<super::events::PreparedQueueFunding>, ()> {
        if self.turn_ctx.events.is_closed() {
            return Err(());
        }
        let Some(budget) = self.turn_ctx.events.queue_budget() else {
            return Ok(None);
        };
        let mut bytes = std::mem::size_of::<SessionEvent>();
        let mut longest_id = self.running.as_ref().map_or("", |r| r.prompt_id.as_str());
        let mut future = self
            .running
            .as_ref()
            .map_or(0, |r| 1 + usize::from(r.admission_open));
        for row in &self.queued {
            bytes = bytes.saturating_add(queue_row_bytes(&row.prompt_id, &row.request));
            if row.prompt_id.len() > longest_id.len() {
                longest_id = &row.prompt_id;
            }
            future += 1
                + usize::from(!row.local_only || row.release_to_turn) * 2
                + usize::from(row.release_to_turn);
        }
        if let Some((id, request, local, deferred)) = extra {
            bytes = bytes.saturating_add(queue_row_bytes(id, request));
            if id.len() > longest_id.len() {
                longest_id = id;
            }
            future += 1 + usize::from(!local || deferred) * 2 + usize::from(deferred);
        }
        // A deferred echo's future id is exactly the current id plus "-run".
        let deferred_rows = self.queued.iter().filter(|r| r.release_to_turn).count()
            + usize::from(extra.is_some_and(|e| e.3));
        let suffix = usize::from(deferred_rows != 0) * "-run".len();
        let max_id_bytes = longest_id.len().saturating_add(suffix);
        bytes = bytes
            .saturating_add(max_id_bytes.saturating_mul(2))
            .saturating_add(deferred_rows * "-run".len());
        let sample_hold = budget
            .try_reserve(
                0,
                bytes.saturating_add(if deferred_rows == 0 { 0 } else { max_id_bytes }),
            )
            .map_err(|_| ())?;
        let mut queued = Vec::with_capacity(self.queued.len() + usize::from(extra.is_some()));
        for row in &self.queued {
            let mut view = queued_prompt_view(row);
            if row.release_to_turn {
                view.prompt_id = deferred_queue_id(&row.prompt_id);
            }
            queued.push(view);
        }
        if let Some((id, request, _, deferred)) = extra {
            let mut view = queue_request_view(id, request, false, false);
            if deferred {
                view.prompt_id = deferred_queue_id(id);
            }
            queued.push(view);
        }
        let mut id = String::with_capacity(max_id_bytes);
        id.push_str(longest_id);
        if suffix != 0 {
            id.push_str("-run");
        }
        let sample = SessionEvent::PromptQueueState {
            running_prompt_id: Some(id.clone()),
            running_key: Some(TurnKey {
                prompt_id: id,
                generation: u64::MAX,
            }),
            queued,
        };
        // One immediate snapshot and a prospective row's PromptQueued notice,
        // plus exactly the remaining lifecycle edges.
        let slots = 1
            + future
            + self.active_leases.len()
            + usize::from(new_lease)
            + usize::from(extra.is_some());
        let payload = super::events::event_payload_bytes(&sample);
        let SessionEvent::PromptQueueState { queued, .. } = &sample else {
            unreachable!()
        };
        let mirror_bytes = max_id_bytes.saturating_mul(2);
        let preview_bytes = std::mem::size_of::<super::QueuePreviews>()
            + 2 * std::mem::size_of::<usize>()
            + queued
                .iter()
                .map(|row| std::mem::size_of::<String>() + row.preview.len())
                .sum::<usize>();
        let owners = payload
            .saturating_add(mirror_bytes)
            .saturating_add(preview_bytes);
        let prepared = self.turn_ctx.events.prepare_queue_funding(
            self.queue_funding.as_ref(),
            &sample,
            slots,
            owners,
        );
        drop((sample, sample_hold));
        prepared
    }

    fn commit_queue_change(&mut self, prepared: Option<super::events::PreparedQueueFunding>) {
        if let Some(prepared) = prepared {
            prepared.commit(&mut self.queue_funding);
        }
    }

    fn queue_unchanged(&self) -> bool {
        let Some((
            SessionEvent::PromptQueueState {
                running_prompt_id,
                running_key,
                queued,
            },
            _,
        )) = &self.last_queue_state
        else {
            return false;
        };
        running_prompt_id.as_deref() == self.running.as_ref().map(|r| r.prompt_id.as_str())
            && running_key.as_ref()
                == self
                    .running
                    .as_ref()
                    .filter(|r| r.admission_open)
                    .map(|r| &r.key)
            && queued.len() == self.queued.len()
            && queued.iter().zip(&self.queued).all(|(view, row)| {
                let (text, images) = queue_request_parts(&row.request);
                view.prompt_id == row.prompt_id
                    && view.text == text
                    && view.image_spans == images
                    && view.inject == row.inject_target.is_some()
                    && view.leased == row.lease_id.is_some()
                    && view.kind
                        == if matches!(row.request, TurnRequest::Prompt { .. }) {
                            QueuedKind::Prompt
                        } else {
                            QueuedKind::Skill
                        }
            })
    }

    pub(super) fn publish_queue_state(&mut self) {
        self.input_version = self.input_version.wrapping_add(1);
        if self.turn_ctx.events.queue_budget().is_some() && self.queue_unchanged() {
            if self.running.is_none() && self.queued.is_empty() && self.active_leases.is_empty() {
                self.queue_funding = None;
            }
            return;
        }
        let bytes = std::mem::size_of::<SessionEvent>()
            + self.running.as_ref().map_or(0, |r| {
                r.prompt_id.len()
                    + if r.admission_open {
                        r.key.prompt_id.len()
                    } else {
                        0
                    }
            })
            + self
                .queued
                .iter()
                .map(|r| queue_row_bytes(&r.prompt_id, &r.request))
                .sum::<usize>();
        // Empty initial state has no accepted obligation yet. It still follows
        // ordinary admission; accepted lifecycle paths never replenish here.
        if self.queue_funding.is_none() && self.turn_ctx.events.queue_budget().is_some() {
            match self.prepare_queue_change(None, false) {
                Ok(prepared) => self.commit_queue_change(prepared),
                Err(()) => {
                    self.fail_queue_budget();
                    return;
                }
            }
        }
        let mirror_bytes = self.running.as_ref().map_or(0, |r| {
            r.prompt_id.len()
                + if r.admission_open {
                    r.key.prompt_id.len()
                } else {
                    0
                }
        });
        let preview_bytes = std::mem::size_of::<super::QueuePreviews>()
            + 2 * std::mem::size_of::<usize>()
            + self
                .queued
                .iter()
                .map(|r| {
                    std::mem::size_of::<String>()
                        + preview_line(queue_request_parts(&r.request).0, 80).len()
                })
                .sum::<usize>();
        let source_and_cache = self
            .queue_funding
            .as_ref()
            .map(|f| {
                let source = f.workspace.take(1, bytes)?;
                let cache = f.workspace.take(0, bytes)?;
                let mirror = f.workspace.take(0, mirror_bytes)?;
                let previews = f.workspace.take(0, preview_bytes)?;
                Ok::<_, protocol::BudgetExceeded>((source, cache, mirror, previews))
            })
            .transpose();
        let owners = match source_and_cache {
            Ok(owners) => owners,
            Err(_) => {
                self.fail_queue_budget();
                return;
            }
        };
        let running_key = self
            .running
            .as_ref()
            .filter(|run| run.admission_open)
            .map(|run| run.key.clone());
        let running_prompt_id = self.running.as_ref().map(|run| run.prompt_id.clone());
        let queued: Vec<_> = self
            .queued
            .iter()
            .filter(|row| is_user_queued(row))
            .map(queued_prompt_view)
            .collect();
        let parent_input_pending = queued.iter().any(|row| !row.leased);
        let event = SessionEvent::PromptQueueState {
            running_prompt_id: running_prompt_id.clone(),
            running_key: running_key.clone(),
            queued: queued.clone(),
        };
        let (source_cache, mirror, preview_hold) =
            if let Some((source, cache, mirror, previews)) = owners {
                (Some((source, cache)), Some(mirror), Some(previews))
            } else {
                (None, None, None)
            };
        self.hub.parent_input.set_pending(parent_input_pending);
        self.hub.admission.set_queue(running_key, mirror);
        let previews = queued.iter().map(|row| row.preview.clone()).collect();
        *self
            .hub
            .queue_preview
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(super::QueuePreviews {
            rows: previews,
            _funding: preview_hold,
        });
        let mut failure = None;
        let result = if let Some((source, cache)) = source_cache {
            let cached = event.clone();
            let result = self.turn_ctx.events.send_queue_prepaid(
                event,
                source,
                self.queue_funding.as_mut().expect("paid queue"),
                &mut failure,
            );
            if result.is_ok() {
                self.last_queue_state = Some((cached, cache));
            }
            result
        } else {
            self.turn_ctx
                .events
                .send(event)
                .map_err(|error| error.store(&mut failure))
        };
        if matches!(result, Err(error) if error.is_budget()) {
            self.fail_queue_budget();
        }
        if self.running.is_none() && self.queued.is_empty() && self.active_leases.is_empty() {
            self.queue_funding = None;
        }
    }

    /// A rejected queue body is not a successful publish. Fail the prompts it
    /// carried and stop the running turn with a resource error, not a cancel.
    fn fail_queue_budget(&mut self) {
        self.turn_ctx.events.note_budget_failure();
        self.fail_queue(TurnOutcome::Error {
            message: "content budget exceeded".into(),
        });
        self.signal_cancel_worker();
    }

    fn exclusive_operation_active(&self) -> bool {
        self.nested_operation_active || self.resources_reload.is_some()
    }

    fn has_reload_in_flight(&self) -> bool {
        self.skills_reload.is_some() || self.resources_reload.is_some()
    }

    fn sampler_gate_closed(&self) -> bool {
        self.running.is_some()
            || self.holding_release.is_some()
            || self.local_hold.is_some()
            || self.exclusive_operation_active()
    }

    fn admit_steer_target(&self, expected: &TurnKey) -> bool {
        self.running
            .as_ref()
            .is_some_and(|run| run.admission_open && !run.injection_closed && run.key == *expected)
    }

    fn close_injection(&mut self, target: &TurnKey) {
        if let Some(run) = self.running.as_mut() {
            if run.key == *target {
                run.injection_closed = true;
                self.input_version = self.input_version.wrapping_add(1);
            }
        }
    }

    fn close_admission(&mut self) {
        let Some(run) = self.running.as_mut() else {
            return;
        };
        if !run.admission_open {
            return;
        }
        run.admission_open = false;
        self.publish_queue_state();
    }

    fn row_is_leased(&self, prompt_id: &str) -> bool {
        self.queued
            .iter()
            .any(|prompt| prompt.prompt_id == prompt_id && prompt.lease_id.is_some())
    }

    fn any_lease_active(&self) -> bool {
        !self.active_leases.is_empty() || self.queued.iter().any(|prompt| prompt.lease_id.is_some())
    }

    fn has_active_lease_for_key(&self, key: &TurnKey) -> bool {
        self.active_leases
            .values()
            .any(|lease| &lease.target == key)
            || self.queued.iter().any(|prompt| {
                prompt.lease_id.is_some() && prompt.inject_target.as_ref() == Some(key)
            })
    }

    fn has_active_lease_for_running(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|run| self.has_active_lease_for_key(&run.key))
    }

    fn clear_target(&mut self, target: &TurnKey, retry_strict_steer: bool) {
        let mut dropped = Vec::new();
        let mut index = 0;
        while index < self.queued.len() {
            if self.queued[index].inject_target.as_ref() == Some(target) {
                if self.queued[index].strict_steer {
                    if let Some(row) = self.queued.remove(index) {
                        dropped.push(row);
                    }
                    continue;
                }
                self.queued[index].inject_target = None;
            }
            index += 1;
        }
        for row in dropped {
            let outcome = if retry_strict_steer {
                TurnOutcome::Error {
                    message: super::commands::STEER_TARGET_ENDED.into(),
                }
            } else {
                TurnOutcome::Cancelled
            };
            self.complete_queued(row, outcome);
        }
    }

    fn merge_running_pending(&mut self, incoming: PendingTurnTransition) {
        let Some(run) = self.running.as_mut() else {
            return;
        };
        run.pending = Some(merge_pending_transition(run.pending.take(), incoming));
    }

    fn signal_cancel_worker(&mut self) {
        if let Some(run) = self.running.as_mut() {
            run.cancel_policy.mark_silent();
            run.cancel.cancel();
            self.turn_ctx.cancel_active_requests(true);
            self.turn_ctx.bridge.kill_foreground_bash();
        }
        self.cancel_skills_reload();
        self.cancel_resources_reload(false);
    }

    fn start_local_query(
        &mut self,
        prompt_id: String,
        text: String,
        cancel: CancellationToken,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if respond_to.is_closed() {
            return;
        }
        if cancel.is_cancelled() || self.cancel_episode.is_some() {
            let _ = respond_to.send(Err("cancelled".into()));
            return;
        }
        if self.sampler_gate_closed() {
            let _ = respond_to.send(Err("session operation in progress".into()));
            return;
        }
        // Reserve both the echo and terminal before accepting the query.
        // The event source owns the payload through physical delivery.
        let generation = self.allocate_turn_generation();
        let events = &self.turn_ctx.events;
        let Ok(completion) = events.prepare_local_completion(&prompt_id) else {
            let _ = respond_to.send(Err("content budget exceeded".into()));
            return;
        };
        let mut start = match events.prepare_turn_start(
            &prompt_id,
            generation,
            SessionEvent::PromptStarted {
                prompt_id: prompt_id.clone(),
                text,
                skill_name: None,
            },
            &mut None,
        ) {
            Ok(start) if start.can_bind_start(&prompt_id, generation) => start,
            _ => {
                let _ = respond_to.send(Err("content budget exceeded".into()));
                return;
            }
        };
        completion.commit();
        if !events.set_turn_generation(&prompt_id, generation) {
            self.complete_before_start(&prompt_id, &TurnOutcome::Cancelled);
            let _ = respond_to.send(Err("completion source unavailable".into()));
            return;
        }
        if !start.bind_committed_start(&prompt_id, generation) || start.send(&mut None).is_err() {
            events.abandon_unpublished_start(&prompt_id, generation);
            let _ = respond_to.send(Err("session event delivery unavailable".into()));
            return;
        }
        if respond_to.send(Ok(())).is_err() {
            let _ = events.send_local_turn_ended(&prompt_id, true, true);
            return;
        }
        self.local_hold = Some(prompt_id);
        self.local_finish = Some(LocalFinish::Pending(cancel));
    }

    async fn handle_insert_local(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        client_submission: Option<ClientSubmission>,
        accepted_to: oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>,
    ) {
        self.coordinator
            .lock()
            .unwrap()
            .set_auto_wake_suppressed(false);
        if self.cancel_episode.is_some() {
            let rejection = client_submission.map_or(
                chat::PromptInsertError::NotInserted,
                ClientSubmission::reject,
            );
            let _ = accepted_to.send(Err(rejection));
            return;
        }
        let (respond_to, _unused) = oneshot::channel();
        let queued = QueuedPrompt {
            prompt_id,
            request: TurnRequest::Prompt {
                text,
                image_spans,
                mention_source: MentionSource::Disabled,
            },
            respond_to,
            inject_target: None,
            lease_id: None,
            client_submission,
            accepted_to: Some(accepted_to),
            persisted_prompt_index: None,
            local_only: true,
            release_to_turn: false,
            execution_permit: None,
            strict_steer: false,
            skill: None,
            is_approval_guidance: false,
        };
        if self.sampler_gate_closed() {
            self.enqueue_queued(queued);
            return;
        }
        self.local_hold = Some(queued.prompt_id.clone());
        self.insert_client_and_start(queued, false).await;
    }

    #[cfg(feature = "test-local-accepted")]
    fn inspect_local_accepted(
        &mut self,
        respond_to: oneshot::Sender<super::LocalAcceptedSnapshot>,
        exit_probe: Option<oneshot::Sender<()>>,
        finish_pause: Option<super::commands::LocalFinishPause>,
    ) {
        if let Some(probe) = exit_probe {
            self.local_actor_exit_probe = Some(probe);
        }
        if let Some(pause) = finish_pause {
            self.local_finish_pause = Some(pause);
        }
        let (active_turn, generation) = self.turn_ctx.events.local_accepted_identity();
        let _ = respond_to.send(super::LocalAcceptedSnapshot {
            local_hold: self.local_hold.clone(),
            active_turn,
            generation,
            running: self.running.is_some(),
            queued: self.queued.len(),
            prompt_started: self.local_started_probe.clone(),
            local_finish_sends: self.local_finished_probe,
        });
    }

    fn finish_local(
        &mut self,
        prompt_id: String,
        reply: String,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        let Some(LocalFinish::Pending(cancel)) = self
            .local_finish
            .as_ref()
            .filter(|_| self.local_hold.as_deref() == Some(prompt_id.as_str()))
        else {
            let _ = respond_to.send(Err("local prompt is no longer active".into()));
            return;
        };
        let cancelled = cancel.is_cancelled();
        #[cfg(feature = "test-local-accepted")]
        self.pause_local_finish(&prompt_id, true, false);
        let text_succeeded = if !cancelled && !reply.is_empty() {
            self.turn_ctx
                .events
                .send(SessionEvent::TextDelta { text: reply })
                .is_ok()
        } else {
            true
        };
        #[cfg(feature = "test-local-accepted")]
        self.pause_local_finish(&prompt_id, false, text_succeeded);
        let terminal =
            self.turn_ctx
                .events
                .send_local_turn_ended(&prompt_id, text_succeeded, cancelled);
        self.local_finish = Some(LocalFinish::Published);
        #[cfg(feature = "test-local-accepted")]
        {
            self.local_finished_probe = Some((text_succeeded, terminal.is_ok()));
        }
        let _ =
            respond_to.send(terminal.map_err(|()| "local terminal delivery unavailable".into()));
    }

    #[cfg(feature = "test-local-accepted")]
    fn pause_local_finish(&mut self, prompt_id: &str, before_text: bool, text_succeeded: bool) {
        if self.local_finish_pause.as_ref().is_some_and(|pause| {
            pause.before_text == before_text
                && (pause.prompt_id.is_empty() || pause.prompt_id == prompt_id)
        }) {
            if let Some(pause) = self.local_finish_pause.take() {
                let _ = pause.reached.send(text_succeeded);
                let _ = pause
                    .resume
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recv_timeout(std::time::Duration::from_secs(3));
            }
        }
    }

    async fn release_local(&mut self, prompt_id: String, start_next: bool) {
        if self.local_hold.as_deref() != Some(prompt_id.as_str()) {
            return;
        }
        self.local_hold = None;
        self.local_finish = None;
        // An ACP prompt that already passed admission is queued with its client
        // submission still attached. Clearing the hold must insert that row.
        // A `{id}-run` model row has no submission and stays queued when start_next is false.
        let admitted_client = self.queued.front().is_some_and(|row| {
            row.client_submission.is_some() && row.persisted_prompt_index.is_none()
        });
        if start_next || admitted_client {
            self.maybe_start_next().await;
        }
        self.publish_queue_state();
    }

    async fn handle_skill_client(&mut self, request: ClientSkillRequest) {
        let ClientSkillRequest {
            prompt_id,
            name,
            args,
            original_input,
            image_spans,
            client_submission,
            accepted_to,
            respond_to,
        } = request;
        if self.cancel_episode.is_some() {
            let rejection = client_submission.reject();
            let _ = accepted_to.send(Err(rejection));
            self.capture_submit_during_episode(prompt_id, original_input, image_spans, respond_to);
            return;
        }
        if self.sampler_gate_closed() {
            self.enqueue_queued(QueuedPrompt {
                prompt_id,
                request: TurnRequest::Skill {
                    name,
                    args,
                    original_input,
                    image_spans,
                    scan_mentions: false,
                },
                respond_to,
                inject_target: None,
                lease_id: None,
                client_submission: Some(client_submission),
                accepted_to: Some(accepted_to),
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
                execution_permit: None,
                strict_steer: false,
                skill: None,
                is_approval_guidance: false,
            });
            return;
        }
        let immediate = self.waiting_user.then(|| {
            self.hub
                .register_immediate_turn_cancel(client_submission.client_cancel())
        });
        let cancel = immediate
            .as_ref()
            .map(|owner| owner.token.clone())
            .unwrap_or_else(|| {
                client_submission
                    .turn_cancel()
                    .map_or_else(CancellationToken::new, |token| token.child_token())
            });
        if self.turn_ctx.extensions.skills_dirty() {
            if let Ok((scanned_epoch, catalog)) =
                self.turn_ctx.extensions.scan_skills_strict(&cancel).await
            {
                if super::reload::publish_skills_catalog_and_commands(&self.turn_ctx, catalog, None)
                    .is_ok()
                {
                    let _ = self
                        .turn_ctx
                        .extensions
                        .clear_skills_dirty_if_epoch(scanned_epoch);
                }
            }
        }
        let loaded = super::turn::load_user_skill_for_client(
            &prompt_id,
            &name,
            &args,
            &original_input,
            &self.turn_ctx,
            &cancel,
        )
        .await;
        let input = match loaded {
            Ok(input) => input,
            Err(outcome) => {
                let rejection = client_submission.reject();
                let _ = accepted_to.send(Err(rejection));
                let _ = respond_to.send(outcome);
                return;
            }
        };
        let request = TurnRequest::Skill {
            name,
            args,
            original_input,
            image_spans,
            scan_mentions: false,
        };
        let queue_prepared =
            match self.prepare_queue_change(Some((&prompt_id, &request, false, false)), false) {
                Ok(prepared) => prepared,
                Err(()) => {
                    let rejection = client_submission.reject();
                    let _ = accepted_to.send(Err(rejection));
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            };
        let completion = match self.turn_ctx.events.prepare_completion(&prompt_id) {
            Ok(prepared) => prepared,
            Err(()) => {
                let rejection = client_submission.reject();
                let _ = accepted_to.send(Err(rejection));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
                return;
            }
        };
        let index = match self.turn_ctx.chat.reserve_prompt_index().await {
            Ok(index) => index,
            Err(_) => {
                let rejection = client_submission.reject();
                let _ = accepted_to.send(Err(rejection));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "prompt was not inserted".into(),
                });
                return;
            }
        };
        let (prepared, meta, user_authored_text) = client_submission.into_parts_with_authored();
        let item = protocol::UserItem {
            content: input.content,
            images: super::commands::image_refs_in_span_order(queue_request_parts(&request).1),
            prompt_index: Some(index),
            skill_invocation: input.skill_invocation,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text,
        };
        match self
            .turn_ctx
            .chat
            .append_client_user(item, prepared, meta)
            .await
        {
            Ok(mut accepted) => {
                completion.commit();
                accepted.prompt_id = prompt_id.clone();
                if accepted_to.send(Ok(accepted)).is_err() {
                    let _ = self.turn_ctx.chat.seal_uncertain_receipt().await;
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "prompt commit outcome is unknown".into(),
                    });
                    return;
                }
                self.commit_queue_change(queue_prepared);
                let start = TurnStart {
                    request,
                    persisted_prompt_index: Some(index),
                };
                let started = if self.waiting_user {
                    self.start_waiting_answer(prompt_id, start, respond_to, true, immediate)
                        .await
                } else {
                    self.start_turn_input(prompt_id, start, respond_to)
                };
                if started {
                    self.publish_queue_state();
                }
            }
            Err(error) => {
                let message = error.to_string();
                let _ = accepted_to.send(Err(error));
                let _ = respond_to.send(TurnOutcome::Error { message });
            }
        }
    }

    async fn handle_prompt(&mut self, request: PromptRequest) {
        let PromptRequest {
            prompt_id,
            text,
            image_spans,
            route,
            respond_to,
            accepted_to,
            client_submission,
            start_if_idle,
        } = request;
        if self.cancel_episode.is_some() {
            let rejection = client_submission.map_or(
                chat::PromptInsertError::NotInserted,
                ClientSubmission::reject,
            );
            if let Some(accepted_to) = accepted_to {
                let _ = accepted_to.send(Err(rejection));
            }
            self.capture_submit_during_episode(prompt_id, text, image_spans, respond_to);
            return;
        }
        let strict_target = route.strict_target();
        if let Some(expected_target) = strict_target {
            if !self.admit_steer_target(expected_target) {
                self.turn_ctx.events.settle_report(&prompt_id, None);
                let rejection = client_submission.map_or(
                    chat::PromptInsertError::NotInserted,
                    ClientSubmission::reject,
                );
                if let Some(accepted_to) = accepted_to {
                    let _ = accepted_to.send(Err(rejection));
                }
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "steer target is not active".into(),
                });
                return;
            }
        }
        // A deferred queue keeps the echo/`-run` split even when the sampler
        // gate is closed. Insert stays deferred until the running turn releases.
        let auto_queue = matches!(route, FollowUpRoute::DeferredQueue);
        let deferred_release = auto_queue && client_submission.is_some();
        let queue_after_barrier = deferred_release && !self.sampler_gate_closed() && start_if_idle;
        let strict_steer = strict_target.is_some();
        let mention_source = match (&client_submission, &route) {
            (Some(submission), _) => submission.mention_source(&text),
            (None, FollowUpRoute::ClientSteer { .. }) => {
                MentionSource::LegacyClient { authored: None }
            }
            (None, _) => MentionSource::Prompt,
        };
        let inject_target = match route {
            FollowUpRoute::Queue | FollowUpRoute::DeferredQueue => None,
            FollowUpRoute::SteerCurrent { expected_target }
            | FollowUpRoute::StrictSteer { expected_target }
            | FollowUpRoute::ClientSteer { expected_target } => self
                .admit_steer_target(&expected_target)
                .then_some(expected_target),
        };
        let request = TurnRequest::Prompt {
            text,
            image_spans,
            mention_source,
        };
        if client_submission.is_some() {
            let mut queued = QueuedPrompt {
                prompt_id,
                request,
                respond_to,
                inject_target,
                lease_id: None,
                client_submission,
                accepted_to,
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
                execution_permit: None,
                strict_steer,
                skill: None,
                is_approval_guidance: false,
            };
            if deferred_release {
                queued.local_only = true;
                queued.release_to_turn = true;
            }
            if self.waiting_user && auto_queue {
                self.enqueue_queued(queued);
                return;
            }
            if queue_after_barrier {
                if self.local_hold.is_none() {
                    self.local_hold = Some(queued.prompt_id.clone());
                }
                self.insert_client_and_start(queued, false).await;
                return;
            }
            if self.sampler_gate_closed() || !start_if_idle {
                self.enqueue_queued(queued);
                return;
            }
            self.insert_client_and_start(queued, false).await;
            return;
        }
        let prepared = self
            .prepare_queue_change(Some((&prompt_id, &request, false, false)), false)
            .and_then(|queue| {
                self.turn_ctx
                    .events
                    .prepare_completion(&prompt_id)
                    .map(|completion| (queue, completion))
            });
        let Ok((queue_prepared, completion)) = prepared else {
            let outcome = TurnOutcome::Error {
                message: "content budget exceeded".into(),
            };
            if let Some(accepted) = accepted_to {
                // An unaccepted client submission owns no completion frame.
                self.turn_ctx.events.settle_report(&prompt_id, None);
                let _ = accepted.send(Err(chat::PromptInsertError::NotInserted));
            } else {
                self.complete_before_start(&prompt_id, &outcome);
            }
            let _ = respond_to.send(outcome);
            return;
        };
        if !strict_steer {
            if let Some(accepted_to) = accepted_to {
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "prompt was not inserted".into(),
                });
                return;
            }
        }
        if let Some(accepted_to) = accepted_to {
            if strict_steer {
                if accepted_to
                    .send(Ok(chat::PromptAccepted {
                        message_id: prompt_id.clone(),
                        prompt_id: prompt_id.clone(),
                        history_epoch: 0,
                    }))
                    .is_err()
                {
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "prompt was not inserted".into(),
                    });
                    return;
                }
            } else {
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "prompt was not inserted".into(),
                });
                return;
            }
        }
        self.commit_queue_change(queue_prepared);
        completion.commit();
        if self.sampler_gate_closed() || !start_if_idle {
            self.enqueue_prompt_with_opts(
                prompt_id,
                request,
                respond_to,
                inject_target,
                strict_steer,
                SubagentTurnOpts::default(),
            );
            return;
        }
        let started = if self.waiting_user {
            self.start_waiting_answer(
                prompt_id,
                TurnStart {
                    request,
                    persisted_prompt_index: None,
                },
                respond_to,
                false,
                None,
            )
            .await
        } else {
            self.start_turn(prompt_id, request, respond_to).await
        };
        if started {
            self.publish_queue_state();
        }
    }

    async fn drain_pending_client_insert(&mut self) {
        self.client_insert_pending = false;
        if self.running.is_some()
            || self.queue_edit_hold.is_some()
            || self.local_hold.is_some()
            || self.exclusive_operation_active()
        {
            return;
        }
        let Some(next) = self.queued.pop_front() else {
            return;
        };
        if next.client_submission.is_some() && next.persisted_prompt_index.is_none() {
            if matches!(next.request, TurnRequest::Skill { .. }) {
                self.start_queued_skill_client(next).await;
                self.publish_queue_state();
                return;
            }
            self.insert_client_and_start(next, true).await;
            self.publish_queue_state();
            return;
        }
        self.queued.push_front(next);
        self.start_next_queued().await;
    }

    async fn start_queued_skill_client(&mut self, next: QueuedPrompt) {
        let QueuedPrompt {
            prompt_id,
            request,
            respond_to,
            client_submission,
            accepted_to,
            ..
        } = next;
        let TurnRequest::Skill {
            name,
            args,
            original_input,
            image_spans,
            ..
        } = request
        else {
            let rejection = client_submission.map_or(
                chat::PromptInsertError::NotInserted,
                ClientSubmission::reject,
            );
            let message = rejection.to_string();
            if let Some(accepted_to) = accepted_to {
                let _ = accepted_to.send(Err(rejection));
            }
            let _ = respond_to.send(TurnOutcome::Error { message });
            return;
        };
        let Some(submission) = client_submission else {
            let _ = respond_to.send(TurnOutcome::Error {
                message: "prompt was not inserted".into(),
            });
            return;
        };
        let Some(accepted_to) = accepted_to else {
            let _ = respond_to.send(TurnOutcome::Error {
                message: submission.reject().to_string(),
            });
            return;
        };
        self.handle_skill_client(ClientSkillRequest {
            prompt_id,
            name,
            args,
            original_input,
            image_spans,
            client_submission: submission,
            accepted_to,
            respond_to,
        })
        .await;
    }

    async fn insert_client_and_start(&mut self, mut queued: QueuedPrompt, already_queued: bool) {
        let Some(submission) = queued.client_submission.take() else {
            self.queued.push_front(queued);
            self.start_next_queued().await;
            return;
        };
        let immediate = (self.waiting_user && !queued.local_only).then(|| {
            self.hub
                .register_immediate_turn_cancel(submission.client_cancel())
        });
        if self.turn_ctx.sampling_blocked && self.running.is_none() {
            if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                self.local_hold = None;
            }
            let rejection = submission.reject();
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(rejection));
            }
            let _ = queued.respond_to.send(TurnOutcome::Error {
                message: "model switch failed".into(),
            });
            return;
        }
        if !turn_request_spans_ok(&queued.request) {
            if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                self.local_hold = None;
            }
            let rejection = submission.reject();
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(rejection));
            }
            let _ = queued.respond_to.send(TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            });
            return;
        }
        let TurnRequest::Prompt {
            text, image_spans, ..
        } = &queued.request
        else {
            if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                self.local_hold = None;
            }
            let rejection = submission.reject();
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(rejection));
            }
            let _ = queued.respond_to.send(TurnOutcome::Error {
                message: "prompt was not inserted".into(),
            });
            return;
        };
        let queue_prepared = match if already_queued {
            Ok(None)
        } else {
            self.prepare_queue_change(
                Some((
                    &queued.prompt_id,
                    &queued.request,
                    queued.local_only,
                    queued.release_to_turn,
                )),
                false,
            )
        } {
            Ok(prepared) => prepared,
            Err(()) => {
                if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                    self.local_hold = None;
                }
                let rejection = submission.reject();
                if let Some(accepted) = queued.accepted_to.take() {
                    let _ = accepted.send(Err(rejection));
                }
                let _ = queued.respond_to.send(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
                return;
            }
        };
        let completion = match if queued.local_only {
            self.turn_ctx
                .events
                .prepare_local_completion(&queued.prompt_id)
        } else {
            self.turn_ctx.events.prepare_completion(&queued.prompt_id)
        } {
            Ok(prepared) => prepared,
            Err(()) => {
                if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                    self.local_hold = None;
                }
                let rejection = submission.reject();
                if let Some(accepted) = queued.accepted_to.take() {
                    let _ = accepted.send(Err(rejection));
                }
                let _ = queued.respond_to.send(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
                return;
            }
        };
        let run_completion = if queued.release_to_turn {
            match self
                .turn_ctx
                .events
                .prepare_completion(&format!("{}-run", queued.prompt_id))
            {
                Ok(prepared) => Some(prepared),
                Err(()) => {
                    if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                        self.local_hold = None;
                    }
                    let rejection = submission.reject();
                    if let Some(accepted) = queued.accepted_to.take() {
                        let _ = accepted.send(Err(rejection));
                    }
                    let _ = queued.respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            }
        } else {
            None
        };
        let local_start = if queued.local_only {
            let generation = self.allocate_turn_generation();
            let mut failure = None;
            let start = self.turn_ctx.events.prepare_turn_start(
                &queued.prompt_id,
                generation,
                SessionEvent::PromptStarted {
                    prompt_id: queued.prompt_id.clone(),
                    text: text.clone(),
                    skill_name: None,
                },
                &mut failure,
            );
            match start {
                Ok(start) if start.can_bind_start(&queued.prompt_id, generation) => {
                    Some((generation, start))
                }
                _ => {
                    if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                        self.local_hold = None;
                    }
                    let rejection = submission.reject();
                    if let Some(accepted) = queued.accepted_to.take() {
                        let _ = accepted.send(Err(rejection));
                    }
                    let _ = queued.respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            }
        } else {
            None
        };
        let text = text.clone();
        let image_spans = image_spans.clone();
        let index = match self.turn_ctx.chat.reserve_prompt_index().await {
            Ok(index) => index,
            Err(_) => {
                if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                    self.local_hold = None;
                }
                let rejection = submission.reject();
                if let Some(accepted_to) = queued.accepted_to.take() {
                    let _ = accepted_to.send(Err(rejection));
                }
                let _ = queued.respond_to.send(TurnOutcome::Error {
                    message: "prompt was not inserted".into(),
                });
                return;
            }
        };
        let local_cancel = (queued.local_only && !queued.release_to_turn)
            .then(|| submission.turn_cancel().unwrap_or_default());
        let (prepared, meta, user_authored_text) = submission.into_parts_with_authored();
        let item = protocol::UserItem {
            content: text,
            images: super::commands::image_refs_in_span_order(&image_spans),
            prompt_index: Some(index),
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text,
        };
        match self
            .turn_ctx
            .chat
            .append_client_user(item, prepared, meta)
            .await
        {
            Ok(mut accepted) => {
                accepted.prompt_id = queued.prompt_id.clone();
                if let Some(accepted_to) = queued.accepted_to.take() {
                    if accepted_to.send(Ok(accepted)).is_err() {
                        let _ = self.turn_ctx.chat.seal_uncertain_receipt().await;
                        let _ = queued.respond_to.send(TurnOutcome::Error {
                            message: "prompt commit outcome is unknown".into(),
                        });
                        return;
                    }
                }
                completion.commit();
                self.commit_queue_change(queue_prepared);
                if let Some((generation, mut local_start)) = local_start {
                    let prompt_id = queued.prompt_id.clone();
                    if !self
                        .turn_ctx
                        .events
                        .set_turn_generation(&prompt_id, generation)
                    {
                        if self.local_hold.as_deref() == Some(prompt_id.as_str()) {
                            self.local_hold = None;
                        }
                        let outcome = TurnOutcome::Error {
                            message: "completion source unavailable".into(),
                        };
                        self.complete_before_start(&prompt_id, &outcome);
                        let _ = queued.respond_to.send(outcome);
                        return;
                    }
                    if self.local_hold.is_none() {
                        self.local_hold = Some(prompt_id.clone());
                    }
                    let started = local_start.bind_committed_start(&prompt_id, generation)
                        && local_start.send(&mut None).is_ok();
                    #[cfg(feature = "test-local-accepted")]
                    {
                        self.local_started_probe = Some((prompt_id.clone(), started));
                    }
                    if !started {
                        self.turn_ctx
                            .events
                            .abandon_unpublished_start(&prompt_id, generation);
                        self.local_hold = None;
                        let _ = queued.respond_to.send(TurnOutcome::Error {
                            message: "session event delivery unavailable".into(),
                        });
                        return;
                    }
                    self.local_finish = local_cancel.map(LocalFinish::Pending);
                    if queued.release_to_turn {
                        if let Some(run_completion) = run_completion {
                            run_completion.commit();
                        }
                        self.queued.push_back(QueuedPrompt {
                            prompt_id: format!("{prompt_id}-run"),
                            request: queued.request,
                            respond_to: queued.respond_to,
                            inject_target: None,
                            lease_id: None,
                            client_submission: None,
                            accepted_to: None,
                            persisted_prompt_index: Some(index),
                            local_only: false,
                            release_to_turn: false,
                            execution_permit: queued.execution_permit,
                            strict_steer: queued.strict_steer,
                            skill: queued.skill,
                            is_approval_guidance: queued.is_approval_guidance,
                        });
                        let _ = self
                            .turn_ctx
                            .events
                            .send_turn_ended(&prompt_id, &TurnOutcome::Empty);
                    }
                    self.publish_queue_state();
                    return;
                }
                if self.sampler_gate_closed() {
                    queued.persisted_prompt_index = Some(index);
                    queued.client_submission = None;
                    queued.accepted_to = None;
                    self.queued.push_back(queued);
                    self.publish_queue_state();
                    return;
                }
                let start = TurnStart {
                    request: queued.request,
                    persisted_prompt_index: Some(index),
                };
                let opts = SubagentTurnOpts {
                    execution_permit: queued.execution_permit,
                    skill: queued.skill,
                };
                let started = if self.waiting_user {
                    self.start_waiting_answer_with_opts(
                        queued.prompt_id,
                        start,
                        queued.respond_to,
                        true,
                        immediate,
                        opts,
                    )
                    .await
                } else {
                    self.start_turn_input_with_wake_opts(
                        queued.prompt_id,
                        start,
                        queued.respond_to,
                        None,
                        opts,
                    )
                };
                if started {
                    self.publish_queue_state();
                }
            }
            Err(error) => {
                let message = error.to_string();
                if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) {
                    self.local_hold = None;
                }
                if let Some(accepted_to) = queued.accepted_to.take() {
                    let _ = accepted_to.send(Err(error));
                }
                let _ = queued.respond_to.send(TurnOutcome::Error { message });
            }
        }
    }

    fn queue_steer(&mut self, prompt_id: String, expected_target: TurnKey) {
        if !self.admit_steer_target(&expected_target) {
            return;
        }
        let Some(index) = self.queued.iter().position(|row| {
            row.prompt_id == prompt_id && row.lease_id.is_none() && row.inject_target.is_none()
        }) else {
            return;
        };
        if !is_user_queued(&self.queued[index]) {
            return;
        }
        let Ok(prepared) = self.prepare_queue_change(None, false) else {
            return;
        };
        self.commit_queue_change(prepared);
        self.queued[index].inject_target = Some(expected_target);
        self.publish_queue_state();
    }

    fn probe_turn_input(&self, key: &TurnKey) -> InputProbe {
        let state = if !self.admit_steer_target(key) {
            InputState::Ineligible
        } else if self.has_active_lease_for_key(key) {
            InputState::Leased
        } else if self
            .queued
            .iter()
            .any(|r| r.injectable(key, self.queue_edit_hold.as_deref()))
        {
            InputState::Ready
        } else if self.queued.iter().any(|r| {
            r.inject_target.as_ref() == Some(key)
                && self.queue_edit_hold.as_ref() == Some(&r.prompt_id)
        }) {
            InputState::Editing
        } else {
            InputState::Empty
        };
        InputProbe {
            version: self.input_version,
            state,
        }
    }

    fn background_active(&self, key: &TurnKey, session: &str) -> bool {
        self.background_admission(key, session, false)
    }

    // A worker may cancel its own sampler on an internal error. Only an
    // accepted control operation or tree fence can veto its exit handoff.
    fn background_admission(&self, key: &TurnKey, session: &str, worker_error: bool) -> bool {
        !self.exit_after_transition
            && self.turn_ctx.executor_session_id == session
            && self.running.as_ref().is_some_and(|run| {
                run.key == *key
                    && run.frozen.is_none()
                    && run.finished_outcome.is_none()
                    && if worker_error {
                        run.pending.is_none()
                    } else {
                        !run.turn_cancel.is_cancelled()
                    }
                    && run.admission_open
            })
    }

    fn check_background_turn(&mut self, request: BackgroundCheck) -> BackgroundAnswer {
        self.check_background_submission(request, false)
    }

    fn check_background_submission(
        &mut self,
        mut request: BackgroundCheck,
        worker_error: bool,
    ) -> BackgroundAnswer {
        let key = request.turn.key.clone();
        if !self.background_admission(&key, &request.session, worker_error) {
            return BackgroundAnswer::Interrupted;
        }
        let Some(inbox) = inbox_probe(&self.turn_ctx, &key) else {
            return BackgroundAnswer::Interrupted;
        };
        if inbox.generation != request.generation {
            return BackgroundAnswer::Interrupted;
        }
        if let Some(run) = self.running.as_mut() {
            run.vetoed_through = run.vetoed_through.max(request.turn.vetoed);
        }
        let local = self.probe_turn_input(&key);
        let mut input = InputTicket {
            veto: None,
            key: key.clone(),
            session: request.session,
            local,
            inbox,
        };
        let successful = matches!(
            request.candidate,
            TurnOutcome::Completed { .. } | TurnOutcome::Empty
        );
        let refused = request.channel == ReportChannel::Refusal;
        if successful
            && !refused
            && request.hard_stop.is_none()
            && (matches!(input.local.state, InputState::Ready | InputState::Leased)
                || input.inbox.steer && input.local.state != InputState::Ineligible)
        {
            return BackgroundAnswer::ContinueInput(input);
        }
        self.drain_task_events();
        let (revision, mut cut, observation) = task_cut(&self.turn_ctx);
        if self.turn_ctx.finish_policy != tools::FinishPolicy::InteractiveRoot
            && successful
            && !refused
            && request.block_limit_reached
            && !cut.actions.is_empty()
        {
            request
                .hard_stop
                .get_or_insert(protocol::BackgroundReportReason::MaxTurns);
        }
        if let Some(run) = &self.running {
            cut.report.handoffs.clone_from(&run.task_handoffs);
        }
        // A failed delivery is an abnormal exit even at a batch boundary.
        // Derive it again on every snapshot, since cleanup may still publish
        // before the failure commits.
        let delivery_failure = (request.cleanup_expired && cut.pending_cleanup().is_some())
            || cut
                .actions
                .values()
                .any(|action| *action == TaskAction::Wait(tools::TaskPhase::Terminal));
        let normal = !request.batch
            && !delivery_failure
            && !refused
            && request.hard_stop.is_none()
            && request.channel == ReportChannel::Final;
        let hard_limit = matches!(
            request.hard_stop,
            Some(
                protocol::BackgroundReportReason::MaxTurns
                    | protocol::BackgroundReportReason::Stationarity
            )
        );
        if hard_limit {
            if let Some(run) = &mut self.running {
                run.limit_on_exit = request.hard_stop;
            }
        }
        let fallback = request.hard_stop.is_some()
            || delivery_failure
            || refused
            || self.abnormal_worker_exit(&key, &request.candidate);
        let registry = &self.turn_ctx.bridge.tasks;
        if self.turn_ctx.finish_policy == tools::FinishPolicy::ChildBlock {
            let final_text = match &request.candidate {
                TurnOutcome::Completed { final_text }
                    if normal && !final_text.trim().is_empty() =>
                {
                    Some(final_text.as_str())
                }
                _ => None,
            };
            if final_text.is_some() || fallback {
                if let Some((transfer, receipt)) = cut.next_handoff(
                    registry,
                    final_text,
                    &key,
                    &self.turn_ctx.executor_session_id,
                    input.inbox.receiver.as_ref(),
                    hard_limit,
                ) {
                    let mut report = protocol::BackgroundTaskReport::default();
                    report.handoffs.push(receipt);
                    // The transfer ticket is provisional. Carry the path
                    // used for this item's capability recheck, while leaving
                    // the final outcome to the fresh post-transfer snapshot.
                    let frozen = Arc::new(FrozenTurn {
                        key,
                        candidate: if fallback && successful {
                            TurnOutcome::Empty
                        } else {
                            request.candidate
                        },
                        report: report.for_owner(&input.inbox.owner).map(Arc::new),
                        vetoed_through: request.turn.vetoed,
                        original_stop: request.hard_stop,
                    });
                    return BackgroundAnswer::Ready(EndTicket {
                        transfer: Some(transfer),
                        input,
                        revision,
                        observation,
                        frozen,
                    });
                }
            }
        } else if self.turn_ctx.finish_policy == tools::FinishPolicy::InteractiveRoot
            && !request.batch
            && !refused
            && successful
        {
            let current = cut.retention_offer(registry);
            if (!current.is_empty() || !request.turn.offered.is_empty())
                && current.len() == cut.actions.len()
            {
                let answer = match &request.candidate {
                    TurnOutcome::Completed { final_text }
                        if request.channel == ReportChannel::Final =>
                    {
                        super::background_finish::retention_answer(
                            final_text,
                            &request.turn.offered,
                            &current,
                        )
                    }
                    _ => Err("The retention reply was missing or incomplete."),
                };
                match answer {
                    Ok(text) if request.hard_stop.is_none() => {
                        request.candidate = TurnOutcome::Completed { final_text: text };
                        cut.report.retained_task_ids = current;
                        cut.actions.clear();
                    }
                    Err(reason) => cut.retry_reason = Some(reason.into()),
                    _ => {}
                }
            }
        }
        if request.block_limit_reached
            && !refused
            && successful
            && (!cut.actions.is_empty() || cut.retry_reason.is_some())
        {
            request
                .hard_stop
                .get_or_insert(protocol::BackgroundReportReason::MaxTurns);
        }
        let cause = match (request.batch, request.hard_stop) {
            (true, Some(reason)) => CheckCause::HardLimit(reason),
            (true, None) => CheckCause::Batch,
            (false, _) => CheckCause::Finish {
                sample: request.sample,
                final_text: match &request.candidate {
                    TurnOutcome::Completed { final_text }
                        if request.channel == ReportChannel::Final =>
                    {
                        Some(final_text)
                    }
                    _ => None,
                },
            },
        };
        // Refusal is an independent provider stop, not a delivery failure or
        // a hard limit. Use the same cut as the end ticket.
        let refusal_blocked = refused && !cut.actions.is_empty();
        let decision = if refusal_blocked
            || (matches!(request.candidate, TurnOutcome::Error { .. }) && cut.actions.is_empty())
        {
            CheckDecision::Allow
        } else if request.cleanup_expired
            && request.hard_stop.is_none()
            && cut.pending_cleanup().is_some()
        {
            CheckDecision::Error(protocol::BackgroundReportReason::DeliveryError)
        } else if successful || request.hard_stop.is_some() {
            evaluate(
                &request.turn,
                &cut,
                &cause,
                &TurnLimits {
                    finish_policy: self.turn_ctx.finish_policy,
                    intervening: false,
                    hard_stop: request.hard_stop,
                },
            )
        } else {
            CheckDecision::Allow
        };
        let reason = match decision {
            CheckDecision::Continue | CheckDecision::Remind(_) => {
                let reminder = if let CheckDecision::Remind(r) = decision {
                    Some(r)
                } else {
                    None
                };
                if reminder.is_some() && !request.batch {
                    input.veto = Some(request.sample);
                }
                return BackgroundAnswer::ContinueWithEvidence(Box::new(Evidence {
                    cut,
                    reminder,
                    input,
                }));
            }
            CheckDecision::Allow => None,
            CheckDecision::Error(reason) => Some(reason),
        };
        let mut report = cut.report;
        report.reason = reason;
        let candidate = if refusal_blocked {
            TurnOutcome::Error {
                message: "Background task verification incomplete. The model refused to continue."
                    .into(),
            }
        } else if let Some(reason) = reason {
            let mut diagnostic = background_verification_error(reason);
            if reason == protocol::BackgroundReportReason::DeliveryError {
                for entry in &report.unresolved {
                    // Delivery and observation remain possible for confirmed
                    // wait errors and for recovered failures with host notices.
                    let Some(TaskAction::Wait(phase)) = cut.actions.get(&entry.task_id) else {
                        continue;
                    };
                    let terminal = *phase == tools::TaskPhase::Terminal;
                    if terminal || (request.cleanup_expired && entry.cleanup_unconfirmed) {
                        let record = self.turn_ctx.bridge.tasks.record_snapshot(&entry.task_id);
                        super::background_finish::append_unverified(
                            &mut diagnostic,
                            &entry.task_id,
                            record.as_ref(),
                            !terminal,
                        );
                    }
                }
            }
            match request.candidate {
                TurnOutcome::Error { message } => TurnOutcome::Error {
                    message: format!("{message}\n{diagnostic}"),
                },
                TurnOutcome::Completed { .. }
                | TurnOutcome::Empty
                | TurnOutcome::MaxTurnsReached { .. }
                | TurnOutcome::StationarityEnded => TurnOutcome::Error {
                    message: diagnostic,
                },
                other => other,
            }
        } else {
            request.candidate
        };
        let frozen = Arc::new(FrozenTurn {
            key,
            candidate,
            report: report.for_owner(&input.inbox.owner).map(Arc::new),
            vetoed_through: if refusal_blocked || reason.is_some() {
                Some(request.sample)
            } else {
                request.turn.vetoed
            },
            original_stop: request.hard_stop,
        });
        BackgroundAnswer::Ready(EndTicket {
            transfer: None,
            input,
            revision,
            observation,
            frozen,
        })
    }

    fn commit_background_turn(&mut self, ticket: EndTicket) -> CommitAnswer {
        self.commit_background_submission(ticket, false)
    }

    fn commit_background_submission(
        &mut self,
        ticket: EndTicket,
        worker_error: bool,
    ) -> CommitAnswer {
        let EndTicket {
            transfer,
            input,
            revision,
            observation,
            frozen,
        } = ticket;
        if !self.background_admission(&input.key, &input.session, worker_error) {
            return CommitAnswer::Interrupted;
        }
        self.drain_task_events();
        if self.probe_turn_input(&input.key) != input.local {
            return CommitAnswer::Retry;
        }
        let mut result = CommitAnswer::Interrupted;
        if let Some(ticket) = &transfer {
            let registry = &self.turn_ctx.bridge.tasks;
            let context = match &frozen.candidate {
                TurnOutcome::Completed { final_text } if frozen.original_stop.is_none() => {
                    registry.service_context(final_text)
                }
                _ => registry.fallback_context(),
            };
            if ticket.recheck_receiver().is_err()
                || context.is_none_or(|(dir, from)| {
                    from != ticket.from
                        || frozen
                            .report
                            .as_ref()
                            .and_then(|r| r.handoffs.first())
                            .is_none_or(|receipt| {
                                dir.receiver(&receipt.task.task_id, &from).as_ref()
                                    != Some(&ticket.to)
                            })
                })
            {
                return CommitAnswer::Retry;
            }
        }
        let drainer = self.turn_ctx.inbox_drainer.clone();
        with_inbox(&drainer, &input.key, |current| {
            if current != input.inbox
                || transfer
                    .as_ref()
                    .is_some_and(|batch| current.receiver.as_ref() != Some(&batch.to))
            {
                result = CommitAnswer::Retry;
                return;
            }
            if let Some(run) = self.running.as_mut() {
                if let Some(ticket) = &transfer {
                    let Some(receipt) = frozen.report.as_ref().and_then(|r| r.handoffs.first())
                    else {
                        return;
                    };
                    let registry = &self.turn_ctx.bridge.tasks;
                    ticket.set_takeover_turn_at_commit(current.takeover_turn.clone());
                    let ok = ticket.commit_at(registry, revision, || {
                        run.frozen.is_none()
                            && run.key == input.key
                            && if worker_error {
                                run.pending.is_none()
                            } else {
                                !run.turn_cancel.is_cancelled()
                            }
                    });
                    result = match ok {
                        Ok(()) => {
                            run.task_handoffs.push(receipt.clone());
                            CommitAnswer::Transferred(frozen.original_stop)
                        }
                        Err(tools::TransferError::LogAdvanced) => {
                            // Keep this item's log and obligation at source.
                            // bind_stop_request clears this exclusion only on
                            // a fresh model submission, never on a cut retry.
                            ticket.decline();
                            CommitAnswer::Deferred
                        }
                        Err(tools::TransferError::Storage) => {
                            ticket.decline();
                            CommitAnswer::Retry
                        }
                        Err(_) => CommitAnswer::Retry,
                    };
                    return;
                }
                result = Self::freeze_at_revision(
                    &self.turn_ctx,
                    run,
                    revision,
                    &observation,
                    &frozen,
                    false,
                );
            }
        });
        if matches!(result, CommitAnswer::Committed(_)) {
            self.publish_queue_state();
        }
        result
    }

    fn claim_background_input(&mut self, input: InputTicket) -> InputClaim {
        if !self.background_active(&input.key, &input.session) {
            return InputClaim::Interrupted;
        }
        if self.probe_turn_input(&input.key) != input.local
            || input.local.state == InputState::Leased
        {
            return InputClaim::Retry;
        }
        // This is the continuation decision. A later inbox acceptance is
        // eligible for the following drain. Never fund or emit under the tree lock.
        let Some(current) = inbox_probe(&self.turn_ctx, &input.key) else {
            return InputClaim::Interrupted;
        };
        if current != input.inbox {
            return InputClaim::Retry;
        }
        if !self.background_active(&input.key, &input.session) {
            return InputClaim::Interrupted;
        }
        if let Some(sample) = input.veto {
            if let Some(run) = self.running.as_mut() {
                run.vetoed_through = run.vetoed_through.max(Some(sample));
            }
            if let Some(d) = &self.turn_ctx.inbox_drainer {
                d.invalidate_background_report(&input.key.prompt_id, sample);
            }
        }
        if input.local.state != InputState::Ready {
            return InputClaim::AgentOnly;
        }
        self.grant_steers(input.key, false)
    }

    fn lease_pending_steers(
        &mut self,
        target: TurnKey,
        respond_to: oneshot::Sender<Option<SteerLease>>,
        allow: bool,
        close_if_empty: bool,
    ) {
        if respond_to.is_closed() {
            return;
        }
        if !allow || !self.admit_steer_target(&target) {
            if close_if_empty {
                self.close_injection(&target);
            }
            let _ = respond_to.send(None);
            return;
        }
        // Legacy safe points retain the existing optional lease contract.
        let lease = match self.grant_steers(target, close_if_empty) {
            InputClaim::Granted(lease) => Some(lease),
            _ => None,
        };
        let _ = respond_to.send(lease);
    }

    fn grant_steers(&mut self, target: TurnKey, close_if_empty: bool) -> InputClaim {
        let matches_row =
            |row: &&QueuedPrompt| row.injectable(&target, self.queue_edit_hold.as_deref());
        let count = self.queued.iter().filter(matches_row).count();
        let payload_bytes = std::mem::size_of::<SteerLease>()
            + target.prompt_id.len()
            + self
                .queued
                .iter()
                .filter(matches_row)
                .map(|row| {
                    queue_row_bytes(&row.prompt_id, &row.request)
                        - std::mem::size_of::<QueuedPromptView>()
                        - preview_line(queue_request_parts(&row.request).0, 80).len()
                        + std::mem::size_of::<SteerPayload>()
                        + if row.request.scans_prompt_mentions() {
                            0
                        } else {
                            row.request.mention_input_bytes()
                        }
                })
                .sum::<usize>();
        let budget = self.turn_ctx.events.queue_budget();
        let funding = match budget
            .as_ref()
            .map(|b| b.try_reserve(0, payload_bytes))
            .transpose()
        {
            Ok(hold) => hold,
            Err(_) => {
                if count == 0 && close_if_empty {
                    self.close_injection(&target);
                }
                return InputClaim::BudgetDenied;
            }
        };
        let lease_id = self.next_lease_id;
        if count == 0 {
            self.next_lease_id = self.next_lease_id.saturating_add(1);
            self.input_version = self.input_version.wrapping_add(1);
            if close_if_empty {
                self.close_injection(&target);
            }
            return InputClaim::Granted(SteerLease {
                lease_id,
                target,
                items: Vec::new(),
                _funding: funding,
                return_lease: None,
            });
        }
        let queue_prepared = match self.prepare_queue_change(None, true) {
            Ok(prepared) => prepared,
            Err(()) => {
                return InputClaim::BudgetDenied;
            }
        };
        // The successful resolution event is prepared before granting the
        // lease, alongside the cancel/drain queue-state obligations.
        let map_funding = match budget
            .as_ref()
            .map(|b| {
                b.try_reserve(
                    0,
                    std::mem::size_of::<ActiveSteerLease>()
                        + target.prompt_id.len()
                        + count * std::mem::size_of::<super::events::PreparedSessionEvent>(),
                )
            })
            .transpose()
        {
            Ok(hold) => hold,
            Err(_) => {
                return InputClaim::BudgetDenied;
            }
        };
        let mut prepared = Vec::with_capacity(if budget.is_some() { count } else { 0 });
        if let Some(budget) = &budget {
            for row in self.queued.iter().filter(matches_row) {
                let steer_event_text = queued_text(row);
                let source = match budget.try_reserve(
                    1,
                    std::mem::size_of::<SessionEvent>()
                        + row.prompt_id.len()
                        + steer_event_text
                            .len()
                            .max(queue_request_parts(&row.request).0.len()),
                ) {
                    Ok(source) => source,
                    Err(_) => {
                        return InputClaim::BudgetDenied;
                    }
                };
                let event = SessionEvent::PromptSteered {
                    prompt_id: row.prompt_id.clone(),
                    text: steer_event_text,
                };
                let mut failure = None;
                match self
                    .turn_ctx
                    .events
                    .prepare_event_reserved(event, Some(source), &mut failure)
                {
                    Ok(event) => prepared.push(event),
                    Err(_) => {
                        return InputClaim::BudgetDenied;
                    }
                }
            }
        }
        self.commit_queue_change(queue_prepared);
        self.next_lease_id = self.next_lease_id.saturating_add(1);
        self.input_version = self.input_version.wrapping_add(1);
        let mut items = Vec::with_capacity(count);
        for row in &mut self.queued {
            if row.injectable(&target, self.queue_edit_hold.as_deref()) {
                row.lease_id = Some(lease_id);
                let scan_prompt_mentions = row.request.scans_prompt_mentions();
                items.push(SteerPayload {
                    prompt_id: row.prompt_id.clone(),
                    text: queued_text(row),
                    image_spans: queued_image_spans(row),
                    skill: row.skill.clone(),
                    scan_prompt_mentions,
                    mention_input: if scan_prompt_mentions {
                        None
                    } else {
                        row.request.mention_input()
                    },
                });
            }
        }
        self.active_leases.insert(
            lease_id,
            ActiveSteerLease {
                target: target.clone(),
                prepared,
                _funding: map_funding,
            },
        );
        self.publish_queue_state();
        InputClaim::Granted(SteerLease {
            lease_id,
            target,
            items,
            _funding: funding,
            return_lease: Some(super::commands::SteerLeaseReturn {
                sender: self.cmd_tx.downgrade(),
                lease_id,
                armed: true,
            }),
        })
    }

    async fn resolve_steer_lease(
        &mut self,
        lease_id: u64,
        persisted_prompt_ids: Vec<String>,
        _reason: SteerResolveReason,
    ) -> bool {
        let Some(mut lease) = self.active_leases.remove(&lease_id) else {
            return false;
        };
        self.hub.wait_steer_resolve_hold().await;
        let target = &lease.target;
        let persisted: std::collections::HashSet<String> =
            persisted_prompt_ids.into_iter().collect();
        let target_prompt_id = target.prompt_id.clone();
        let mut index = 0;
        while index < self.queued.len() {
            let is_lease_row = self.queued[index].lease_id == Some(lease_id);
            if is_lease_row && persisted.contains(&self.queued[index].prompt_id) {
                let row = self.queued.remove(index).expect("leased row");
                if self.queue_edit_hold.as_deref() == Some(row.prompt_id.as_str()) {
                    self.queue_edit_hold = None;
                }
                let mut failure = None;
                let result =
                    if self.turn_ctx.events.queue_budget().is_some() {
                        match lease.prepared.iter().position(|event| {
                            event.steered_prompt_id() == Some(row.prompt_id.as_str())
                        }) {
                            Some(index) => lease.prepared.remove(index).send(&mut failure),
                            None => Err(SessionSendError::Budget(SessionEvent::PromptSteered {
                                prompt_id: String::new(),
                                text: String::new(),
                            })
                            .store(&mut failure)),
                        }
                    } else {
                        self.turn_ctx
                            .events
                            .send(SessionEvent::PromptSteered {
                                prompt_id: row.prompt_id.clone(),
                                text: queued_text(&row),
                            })
                            .map_err(|error| error.store(&mut failure))
                    };
                self.turn_ctx.events.finish_before_start(&row.prompt_id);
                let budget_failed = matches!(result, Err(error) if error.is_budget());
                if budget_failed {
                    self.turn_ctx.events.note_budget_failure();
                    self.signal_cancel_worker();
                }
                // The interjection is already in history, even if publishing its event failed.
                let outcome = if budget_failed && !row.strict_steer {
                    TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    }
                } else {
                    TurnOutcome::Steered {
                        target_prompt_id: target_prompt_id.clone(),
                    }
                };
                let _ = row.respond_to.send(outcome);
            } else {
                index += 1;
            }
        }
        let pending = self
            .running
            .as_ref()
            .filter(|run| &run.key == target)
            .and_then(|run| run.pending.clone());
        let mut dropped_strict = Vec::new();
        let mut idx = 0;
        while idx < self.queued.len() {
            if self.queued[idx].lease_id == Some(lease_id) {
                self.queued[idx].lease_id = None;
                if pending.is_none() {
                    if self.queued[idx].strict_steer {
                        if let Some(row) = self.queued.remove(idx) {
                            dropped_strict.push(row);
                        }
                        continue;
                    }
                    self.queued[idx].inject_target = None;
                }
            }
            idx += 1;
        }
        for row in dropped_strict {
            self.complete_queued(row, TurnOutcome::Cancelled);
        }
        if self.has_active_lease_for_key(target) {
            self.publish_queue_state();
            return false;
        }
        self.deferred.extend(self.pending_checks.drain(..));
        self.apply_resolved_target(target);
        self.publish_queue_state();
        self.complete_running_if_ready().await
    }

    fn apply_resolved_target(&mut self, target: &TurnKey) {
        let pending = self
            .running
            .as_ref()
            .filter(|run| run.key == *target)
            .and_then(|run| run.pending.clone());
        match pending {
            Some(PendingTurnTransition::Cancel {
                drop_queue: true,
                quiet_drop,
            }) => {
                self.drain_cancel_episode(quiet_drop);
            }
            Some(PendingTurnTransition::Shutdown) | Some(PendingTurnTransition::Delete) => {
                self.fail_queue(TurnOutcome::Cancelled);
            }
            Some(PendingTurnTransition::QueueSendNow { prompt_id }) => {
                self.move_queued_to_front(&prompt_id);
                self.clear_target(target, false);
            }
            Some(PendingTurnTransition::Cancel {
                drop_queue: false, ..
            })
            | Some(PendingTurnTransition::TerminalError) => {
                self.clear_target(target, false);
            }
            Some(PendingTurnTransition::Finish) | None => {}
        }
    }

    fn ready_to_complete_running(&self) -> bool {
        let Some(run) = self.running.as_ref() else {
            return false;
        };
        run.finished_outcome.is_some() && !self.has_active_lease_for_key(&run.key)
    }

    fn reject_steered_turn_ended(outcome: TurnOutcome) -> TurnOutcome {
        match outcome {
            TurnOutcome::Steered { .. } => {
                debug_assert!(false, "TurnEnded must never carry TurnOutcome::Steered");
                TurnOutcome::Error {
                    message: "internal protocol error: steered outcome on turn end".into(),
                }
            }
            other => other,
        }
    }

    fn settle_dropped_queued_turn(&mut self, mut queued: QueuedPrompt, outcome: TurnOutcome) {
        self.turn_ctx.events.settle_report(&queued.prompt_id, None);
        let host_permit = queued.execution_permit.take();
        let dropped_turn = match queued.request {
            TurnRequest::AgentWake {
                turn_id,
                execution_permit,
                ..
            } => Some((turn_id, execution_permit.or(host_permit))),
            _ => host_permit.map(|permit| (queued.prompt_id.clone(), Some(permit))),
        };
        if let Some((turn_id, execution_permit)) = dropped_turn {
            let settled = Self::reject_steered_turn_ended(outcome.clone());
            if let Some(taint) = &self.turn_ctx.caller_taint {
                taint.note_turn_finished(&turn_id);
            }
            self.turn_ctx.events.finish_before_start(&turn_id);
            let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
                report: None,
                prompt_id: turn_id.clone(),
                outcome: settled.clone(),
            });
            self.emit_turn_ended_hook(&turn_id, &settled);
            if let Some(drainer) = &self.turn_ctx.inbox_drainer {
                let _ = drainer.on_turn_finished_and_claim_next(&turn_id, &settled, false, false);
            }
            drop(execution_permit);
        }
        let _ = queued.respond_to.send(outcome);
    }

    fn complete_queued(&mut self, mut queued: QueuedPrompt, outcome: TurnOutcome) {
        self.turn_ctx.events.settle_report(&queued.prompt_id, None);
        // Strict steers can be discarded directly when their target or lease ends.
        self.release_queue_edit_hold(&queued.prompt_id);
        let accepted = queued.persisted_prompt_index.is_some()
            || (queued.client_submission.is_none() && queued.accepted_to.is_none());
        if accepted && (is_user_queued(&queued) || queued.is_approval_guidance) {
            self.complete_before_start(&queued.prompt_id, &outcome);
        }
        if queued.persisted_prompt_index.is_none() {
            let rejection = queued.client_submission.take().map_or(
                chat::PromptInsertError::NotInserted,
                ClientSubmission::reject,
            );
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(rejection));
            }
        }
        if let TurnRequest::Skill { .. } = &queued.request {
            let invocation = match &outcome {
                TurnOutcome::Cancelled => InvocationOutcome::Cancelled,
                _ => InvocationOutcome::Failed,
            };
            let _ = self
                .turn_ctx
                .events
                .send(SessionEvent::SkillInvocationUpdated {
                    prompt_id: queued.prompt_id.clone(),
                    phase: None,
                    outcome: Some(invocation),
                    display: None,
                    error: Some(match &outcome {
                        TurnOutcome::Cancelled => "cancelled".into(),
                        TurnOutcome::Error { message } => message.clone(),
                        _ => "failed".into(),
                    }),
                });
        }
        self.settle_dropped_queued_turn(queued, outcome);
    }

    fn has_pending_approval_guidance(&self, only_prompt_id: Option<&str>) -> bool {
        self.queued.iter().any(|entry| {
            entry.is_approval_guidance && only_prompt_id.is_none_or(|id| entry.prompt_id == id)
        })
    }

    /// Cancels unstarted synthetic approval-guidance entries in `self.queued`
    /// while preserving all user-queued and agent-wake entries.
    fn cancel_pending_approval_guidance_entries(&mut self, only_prompt_id: Option<&str>) -> bool {
        let mut cancelled = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.queued.len());
        while let Some(entry) = self.queued.pop_front() {
            let matches =
                entry.is_approval_guidance && only_prompt_id.is_none_or(|id| entry.prompt_id == id);
            if matches {
                if self.release_selected.as_deref() == Some(entry.prompt_id.as_str()) {
                    self.release_selected = None;
                }
                cancelled.push(entry);
            } else {
                remaining.push_back(entry);
            }
        }
        self.queued = remaining;
        let removed_any = !cancelled.is_empty();
        for entry in cancelled {
            self.complete_queued(entry, TurnOutcome::Cancelled);
        }
        removed_any
    }

    fn complete_before_start(&self, prompt_id: &str, outcome: &TurnOutcome) {
        self.complete_before_start_with_idle(prompt_id, outcome, false);
    }

    fn complete_before_start_with_idle(
        &self,
        prompt_id: &str,
        outcome: &TurnOutcome,
        report_idle: bool,
    ) {
        self.turn_ctx.events.settle_report(prompt_id, None);
        if self
            .turn_ctx
            .events
            .send(SessionEvent::PromptCompletedBeforeStart {
                prompt_id: prompt_id.to_owned(),
                outcome: outcome.clone(),
                report_idle,
            })
            .is_err()
        {
            // The actor has sealed this not-started operation. Any unused
            // funding can retire; no physical frame was created.
            self.turn_ctx.events.finish_before_start(prompt_id);
        }
    }

    fn notify_unspawned_agent_wake_end(
        &self,
        request: &TurnRequest,
        prompt_id: &str,
        outcome: &TurnOutcome,
    ) {
        self.notify_unspawned_admitted_turn_end(request, false, prompt_id, outcome);
    }

    fn notify_unspawned_admitted_turn_end(
        &self,
        request: &TurnRequest,
        has_host_permit: bool,
        prompt_id: &str,
        outcome: &TurnOutcome,
    ) {
        if has_host_permit || matches!(request, TurnRequest::AgentWake { .. }) {
            self.emit_turn_ended_hook(prompt_id, outcome);
            if let Some(drainer) = &self.turn_ctx.inbox_drainer {
                let _ = drainer.on_turn_finished_and_claim_next(prompt_id, outcome, false, false);
            }
        }
    }

    fn fail_queue(&mut self, outcome: TurnOutcome) {
        self.queue_edit_hold = None;
        let drained: Vec<_> = self.queued.drain(..).collect();
        for queued in drained {
            self.complete_queued(queued, outcome.clone());
        }
    }

    fn fail_blocked_queue(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        self.fail_queue(TurnOutcome::Error {
            message: "model switch failed".into(),
        });
        self.publish_queue_state();
    }

    fn begin_cancel_episode(&mut self, quiet: bool) {
        if self.cancel_episode.is_none() {
            self.cancel_episode = Some(CancelEpisode {
                quiet,
                drained: false,
                restore: Vec::new(),
            });
        }
    }

    fn quiet_drop_queue(&mut self) -> Vec<RestoredQueueItem> {
        self.queue_edit_hold = None;
        let drained: Vec<_> = self.queued.drain(..).collect();
        let mut restored = Vec::with_capacity(drained.len());
        for mut queued in drained {
            let accepted = queued.persisted_prompt_index.is_some()
                || (queued.client_submission.is_none() && queued.accepted_to.is_none());
            if is_user_queued(&queued) {
                if accepted {
                    self.complete_before_start(&queued.prompt_id, &TurnOutcome::Cancelled);
                }
                restored.push(RestoredQueueItem {
                    prompt_id: queued.prompt_id.clone(),
                    text: queued_text(&queued),
                    image_spans: queued_image_spans(&queued),
                });
            } else if queued.is_approval_guidance && accepted {
                self.complete_before_start(&queued.prompt_id, &TurnOutcome::Cancelled);
            }
            if queued.persisted_prompt_index.is_none() {
                let rejection = queued.client_submission.take().map_or(
                    chat::PromptInsertError::NotInserted,
                    ClientSubmission::reject,
                );
                if let Some(accepted_to) = queued.accepted_to.take() {
                    let _ = accepted_to.send(Err(rejection));
                }
            }
            self.settle_dropped_queued_turn(queued, TurnOutcome::Cancelled);
        }
        restored
    }

    fn drain_cancel_episode(&mut self, quiet: bool) {
        if self.cancel_episode.is_none()
            || self
                .cancel_episode
                .as_ref()
                .is_some_and(|episode| episode.drained)
        {
            return;
        }
        let mut batch = if quiet {
            self.quiet_drop_queue()
        } else {
            self.fail_queue(TurnOutcome::Cancelled);
            Vec::new()
        };
        let episode = self.cancel_episode.as_mut().expect("episode");
        batch.append(&mut episode.restore);
        episode.restore = batch;
        episode.drained = true;
    }

    fn finish_cancel_episode(&mut self) -> Vec<RestoredQueueItem> {
        self.cancel_episode
            .take()
            .map(|episode| episode.restore)
            .unwrap_or_default()
    }

    fn absorb_mailbox_submits_during_episode(&mut self) {
        if self.cancel_episode.is_none() {
            return;
        }
        while let Ok(cmd) = self.mailbox.try_recv() {
            match cmd {
                SessionCommand::Prompt {
                    prompt_id,
                    text,
                    image_spans,
                    respond_to,
                    accepted_to,
                    client_submission,
                    ..
                } => {
                    let rejection = client_submission.map_or(
                        chat::PromptInsertError::NotInserted,
                        ClientSubmission::reject,
                    );
                    if let Some(accepted_to) = accepted_to {
                        let _ = accepted_to.send(Err(rejection));
                    }
                    self.capture_submit_during_episode(prompt_id, text, image_spans, respond_to);
                }
                SessionCommand::SkillPrompt {
                    prompt_id,
                    original_input,
                    image_spans,
                    respond_to,
                    ..
                } => {
                    self.capture_submit_during_episode(
                        prompt_id,
                        original_input,
                        image_spans,
                        respond_to,
                    );
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    Self::finish_cancelled_subagent_submit(accept, respond_to);
                }
                other => self.deferred.push_back(other),
            }
        }
    }

    fn ack_finished_cancel_episode(
        &mut self,
        acks: &mut Vec<oneshot::Sender<Vec<RestoredQueueItem>>>,
        turn_acks: &mut Vec<oneshot::Sender<tools::HostCancelOutcome>>,
        turn_outcome: tools::HostCancelOutcome,
    ) {
        self.absorb_mailbox_submits_during_episode();
        let restored = self.finish_cancel_episode();
        for ack in acks.drain(..) {
            let _ = ack.send(restored.clone());
        }
        for ack in turn_acks.drain(..) {
            let _ = ack.send(turn_outcome.clone());
        }
    }

    fn capture_submit_during_episode(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) -> bool {
        let Some(episode) = self.cancel_episode.as_mut() else {
            return false;
        };
        if episode.quiet && episode.restore.iter().all(|row| row.prompt_id != prompt_id) {
            episode.restore.push(RestoredQueueItem {
                prompt_id,
                text,
                image_spans,
            });
        }
        let _ = respond_to.send(TurnOutcome::Cancelled);
        true
    }

    /// Native local commands and sampler turns are distinct operations. They
    /// consume the same actual generation space before publishing their start.
    fn allocate_turn_generation(&mut self) -> u64 {
        // Reloaded children share a native id; reliable sources must also be
        // newer than an incarnation previously observed by their supervisor.
        static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        if self.turn_ctx.events.is_reliable() {
            NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        } else {
            let generation = self.next_turn_generation;
            self.next_turn_generation = self.next_turn_generation.saturating_add(1);
            generation
        }
    }

    async fn start_turn(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) -> bool {
        self.start_turn_with_opts(prompt_id, request, respond_to, SubagentTurnOpts::default())
            .await
    }

    async fn start_turn_with_opts(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
        opts: SubagentTurnOpts,
    ) -> bool {
        if !matches!(
            request,
            TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. }
        ) {
            self.flush_pending_task_notices_before_user_turn().await;
        } else if matches!(request, TurnRequest::AgentWake { .. }) {
            // Pull completed background task events into `self.coordinator` before
            // the `AgentWake` turn worker flushes pending notices into chat.
            self.drain_task_events();
        }
        let persisted_prompt_index = match (&request, opts.skill.as_ref()) {
            (TurnRequest::Prompt { image_spans, .. }, Some(skill)) => {
                let index = match self.turn_ctx.chat.reserve_prompt_index().await {
                    Ok(index) => index,
                    Err(error) => {
                        let outcome = TurnOutcome::Error {
                            message: error.to_string(),
                        };
                        self.complete_before_start(&prompt_id, &outcome);
                        self.notify_unspawned_admitted_turn_end(
                            &request,
                            opts.execution_permit.is_some(),
                            &prompt_id,
                            &outcome,
                        );
                        let _ = respond_to.send(outcome);
                        return false;
                    }
                };
                if let Err(error) = self
                    .turn_ctx
                    .chat
                    .push_item(protocol::ConversationItem::User(protocol::UserItem {
                        client_message: None,
                        content: skill.expanded_text.clone(),
                        images: super::commands::image_refs_in_span_order(image_spans),
                        prompt_index: Some(index),
                        skill_invocation: Some(skill.display.clone()),
                        created_at: None,
                        interjection: false,
                        user_authored_text: Some(skill.display.original_input.clone()),
                    }))
                    .await
                {
                    let outcome = TurnOutcome::Error {
                        message: error.to_string(),
                    };
                    self.complete_before_start(&prompt_id, &outcome);
                    self.notify_unspawned_admitted_turn_end(
                        &request,
                        opts.execution_permit.is_some(),
                        &prompt_id,
                        &outcome,
                    );
                    let _ = respond_to.send(outcome);
                    return false;
                }
                Some(index)
            }
            _ => None,
        };
        self.start_turn_input_with_wake_opts(
            prompt_id,
            TurnStart {
                request,
                persisted_prompt_index,
            },
            respond_to,
            None,
            opts,
        )
    }

    /// Prepare all fallible start resources before consuming a persisted
    /// question. Neither the future source nor PromptStarted is published
    /// until the actor-owned history rewrite has committed.
    async fn start_waiting_answer(
        &mut self,
        prompt_id: String,
        start_input: TurnStart,
        respond_to: oneshot::Sender<TurnOutcome>,
        report_idle: bool,
        immediate: Option<super::ImmediateTurnOwner>,
    ) -> bool {
        self.start_waiting_answer_with_opts(
            prompt_id,
            start_input,
            respond_to,
            report_idle,
            immediate,
            SubagentTurnOpts::default(),
        )
        .await
    }

    async fn start_waiting_answer_with_opts(
        &mut self,
        prompt_id: String,
        start_input: TurnStart,
        respond_to: oneshot::Sender<TurnOutcome>,
        report_idle: bool,
        immediate: Option<super::ImmediateTurnOwner>,
        mut opts: SubagentTurnOpts,
    ) -> bool {
        let has_host_permit = opts.execution_permit.is_some();
        let immediate = immediate.unwrap_or_else(|| self.hub.register_immediate_turn_cancel(None));
        self.turn_ctx.events.clear_budget_failure();
        if immediate.token.is_cancelled() {
            let outcome = super::turn::finish_cancelled_turn(
                &self.turn_ctx,
                &immediate.record_policy,
                start_input.persisted_prompt_index.is_some(),
            )
            .await;
            drop(opts.execution_permit.take());
            self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
            self.notify_unspawned_admitted_turn_end(
                &start_input.request,
                has_host_permit,
                &prompt_id,
                &outcome,
            );
            let _ = respond_to.send(outcome);
            return false;
        }
        let request = &start_input.request;
        let error = if self
            .unavailable_providers()
            .contains(&self.turn_ctx.route_name)
        {
            Some("provider is disabled")
        } else if self.turn_ctx.sampling_blocked {
            Some("model switch failed")
        } else if !turn_request_spans_ok(request) {
            Some("image attachment state invalid")
        } else if !self.turn_ctx.events.can_set_turn_generation(&prompt_id) {
            Some("completion source unavailable")
        } else {
            None
        };
        if let Some(message) = error {
            let outcome = TurnOutcome::Error {
                message: message.into(),
            };
            drop(opts.execution_permit.take());
            self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            if self.turn_ctx.sampling_blocked {
                self.fail_blocked_queue();
            }
            return false;
        }
        let generation = self.allocate_turn_generation();
        let (text, skill_name) = if let Some(skill) = opts.skill.as_ref() {
            (
                skill.display.original_input.clone(),
                Some(skill.name.clone()),
            )
        } else {
            match request {
                TurnRequest::Prompt { text, .. } => (text.clone(), None),
                TurnRequest::Skill {
                    name,
                    original_input,
                    ..
                } => (original_input.clone(), Some(name.clone())),
                TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => {
                    (String::new(), None)
                }
            }
        };
        let event = SessionEvent::PromptStarted {
            prompt_id: prompt_id.clone(),
            text,
            skill_name,
        };
        let mut prepared = {
            let mut failure = None;
            match self.turn_ctx.events.prepare_turn_start(
                &prompt_id,
                generation,
                event,
                &mut failure,
            ) {
                Ok(prepared) => prepared,
                Err(_) => {
                    self.turn_ctx.events.note_budget_failure();
                    let outcome = TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    };
                    drop(opts.execution_permit.take());
                    self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
                    self.notify_unspawned_admitted_turn_end(
                        request,
                        has_host_permit,
                        &prompt_id,
                        &outcome,
                    );
                    let _ = respond_to.send(outcome);
                    return false;
                }
            }
        };
        if !prepared.can_bind_start(&prompt_id, generation) {
            let outcome = TurnOutcome::Error {
                message: "completion source unavailable".into(),
            };
            drop(opts.execution_permit.take());
            self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        let mirror_hold = match self
            .queue_funding
            .as_ref()
            .map(|funding| funding.workspace.take(0, prompt_id.len()))
            .transpose()
        {
            Ok(hold) => hold,
            Err(_) => {
                let outcome = TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                };
                drop(opts.execution_permit.take());
                self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
        };
        let check = self
            .hub
            .turn_admission
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(check) = check.as_ref() {
            let mut scope = self.turn_ctx.provider_scope.clone();
            if !self.turn_ctx.route_name.is_empty() {
                scope.provider_id = self.turn_ctx.route_name.clone();
            }
            if let Err(message) = check(&scope) {
                let outcome = TurnOutcome::Error { message };
                drop(opts.execution_permit.take());
                self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome.clone());
                self.fail_queue(outcome);
                self.publish_queue_state();
                return false;
            }
        }
        let sampling = match self
            .consume_waiting_question_checked(immediate.shared())
            .await
        {
            Ok(sampling) => sampling,
            Err(error) => {
                let outcome = if immediate.token.is_cancelled() {
                    super::turn::finish_cancelled_turn(
                        &self.turn_ctx,
                        &immediate.record_policy,
                        start_input.persisted_prompt_index.is_some(),
                    )
                    .await
                } else {
                    TurnOutcome::Error {
                        message: waiting_question_error(&error).into(),
                    }
                };
                drop(opts.execution_permit.take());
                self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
        };
        // The admission callback claimed this exact per-turn sampling authority
        // before the history commit. Later revocation affects the next turn,
        // not this already admitted one.
        if self.turn_ctx.events.is_reliable() {
            if !self
                .turn_ctx
                .events
                .set_turn_generation(&prompt_id, generation)
            {
                let outcome = TurnOutcome::Error {
                    message: "completion source unavailable".into(),
                };
                drop(opts.execution_permit.take());
                self.complete_before_start_with_idle(&prompt_id, &outcome, report_idle);
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
            if !prepared.bind_committed_start(&prompt_id, generation) {
                self.turn_ctx
                    .events
                    .abandon_unpublished_start(&prompt_id, generation);
                let outcome = TurnOutcome::Error {
                    message: "completion source unavailable".into(),
                };
                drop(opts.execution_permit.take());
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
        }
        let send_failed = {
            let mut failure = None;
            prepared.send(&mut failure).is_err()
        };
        if send_failed {
            self.turn_ctx
                .events
                .abandon_unpublished_start(&prompt_id, generation);
            let outcome = TurnOutcome::Error {
                message: "session event delivery unavailable".into(),
            };
            drop(opts.execution_permit.take());
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        self.turn_ctx.events.turn_stop_log().start(generation);
        self.hub.admission.note_prompt_started(mirror_hold);
        if let Some(hook) = self
            .hub
            .prompt_started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            hook(&prompt_id);
        }
        self.spawn_started_turn(
            prompt_id,
            start_input,
            respond_to,
            generation,
            Some(sampling),
            Some(immediate),
            false,
            opts.execution_permit,
        )
    }

    fn start_turn_input(
        &mut self,
        prompt_id: String,
        start_input: TurnStart,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) -> bool {
        self.start_turn_input_with_wake(prompt_id, start_input, respond_to, None)
    }

    fn start_turn_input_with_wake(
        &mut self,
        prompt_id: String,
        start_input: TurnStart,
        respond_to: oneshot::Sender<TurnOutcome>,
        wake: Option<(u64, PreparedSessionEvent)>,
    ) -> bool {
        self.start_turn_input_with_wake_opts(
            prompt_id,
            start_input,
            respond_to,
            wake,
            SubagentTurnOpts::default(),
        )
    }

    fn start_turn_input_with_wake_opts(
        &mut self,
        prompt_id: String,
        start_input: TurnStart,
        respond_to: oneshot::Sender<TurnOutcome>,
        wake: Option<(u64, PreparedSessionEvent)>,
        opts: SubagentTurnOpts,
    ) -> bool {
        self.turn_ctx.events.clear_budget_failure();
        let has_host_permit = opts.execution_permit.is_some();
        let request = &start_input.request;
        if (has_host_permit || matches!(request, TurnRequest::AgentWake { .. }))
            && self
                .turn_ctx
                .inbox_drainer
                .as_ref()
                .is_some_and(|drainer| drainer.interrupt_requested(&prompt_id))
        {
            let outcome = TurnOutcome::Cancelled;
            self.complete_before_start(&prompt_id, &outcome);
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        if self
            .unavailable_providers()
            .contains(&self.turn_ctx.route_name)
        {
            let outcome = TurnOutcome::Error {
                message: "provider is disabled".into(),
            };
            self.complete_before_start(&prompt_id, &outcome);
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        if self.turn_ctx.sampling_blocked {
            let outcome = TurnOutcome::Error {
                message: "model switch failed".into(),
            };
            self.complete_before_start(&prompt_id, &outcome);
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            self.fail_blocked_queue();
            return false;
        }
        if !turn_request_spans_ok(request) {
            let outcome = TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            };
            self.complete_before_start(&prompt_id, &outcome);
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        let generation = wake.as_ref().map_or_else(
            || self.allocate_turn_generation(),
            |(generation, _)| *generation,
        );
        if self.turn_ctx.events.is_reliable()
            && !self
                .turn_ctx
                .events
                .set_turn_generation(&prompt_id, generation)
        {
            let outcome = TurnOutcome::Error {
                message: "completion source unavailable".into(),
            };
            self.complete_before_start(&prompt_id, &outcome);
            self.notify_unspawned_admitted_turn_end(request, has_host_permit, &prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        if let Some((_, mut start)) = wake {
            let mut failure = None;
            if !start.bind_committed_start(&prompt_id, generation)
                || start.send(&mut failure).is_err()
            {
                self.turn_ctx
                    .events
                    .abandon_unpublished_start(&prompt_id, generation);
                let outcome = TurnOutcome::Error {
                    message: "background wake event delivery unavailable".into(),
                };
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
        }
        self.turn_ctx.events.turn_stop_log().start(generation);
        let is_synthetic_wake = matches!(
            request,
            TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. }
        );
        let is_child_agent_wake = matches!(request, TurnRequest::AgentWake { .. })
            && (self.turn_ctx.event_correlation.is_some()
                || self
                    .turn_ctx
                    .caller_taint
                    .as_ref()
                    .is_some_and(|t| !t.is_root()));
        let is_root_bg_wake = matches!(request, TurnRequest::BackgroundWake)
            && self
                .turn_ctx
                .caller_taint
                .as_ref()
                .is_some_and(|t| t.is_root());
        let execution_permit = opts.execution_permit.or_else(|| match request {
            TurnRequest::AgentWake {
                execution_permit, ..
            } => execution_permit.clone(),
            _ => None,
        });
        if !is_synthetic_wake || is_child_agent_wake {
            let (text, skill_name) = if let Some(skill) = opts.skill.as_ref() {
                (
                    skill.display.original_input.clone(),
                    Some(skill.name.clone()),
                )
            } else {
                match request {
                    TurnRequest::Prompt { text, .. } => (text.clone(), None),
                    TurnRequest::Skill {
                        name,
                        original_input,
                        ..
                    } => (original_input.clone(), Some(name.clone())),
                    TurnRequest::BackgroundWake => (String::new(), None),
                    TurnRequest::AgentWake {
                        origin_message_id, ..
                    } => {
                        let body = if is_child_agent_wake {
                            self.turn_ctx
                                .inbox_drainer
                                .as_ref()
                                .and_then(|drainer| {
                                    drainer.wake_prompt_text(origin_message_id.as_deref())
                                })
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                        (body, None)
                    }
                }
            };
            if matches!(
                self.turn_ctx.events.send(SessionEvent::PromptStarted {
                    prompt_id: prompt_id.clone(),
                    text,
                    skill_name,
                }),
                Err(SessionSendError::Budget(_))
            ) {
                self.turn_ctx.events.note_budget_failure();
                let outcome = TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                };
                self.emit_stopped(&prompt_id, &outcome);
                let _ = self
                    .turn_ctx
                    .events
                    .send_turn_ended(&prompt_id.clone(), &outcome);
                drop(execution_permit);
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
        }
        let mirror_hold = match self
            .queue_funding
            .as_ref()
            .map(|funding| funding.workspace.take(0, prompt_id.len()))
            .transpose()
        {
            Ok(hold) => hold,
            Err(_) => {
                let outcome = TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                };
                self.finish_turn_diagnostics(&prompt_id, &outcome);
                let _ = self.turn_ctx.events.send_turn_ended(&prompt_id, &outcome);
                drop(execution_permit);
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
        };
        self.hub.admission.note_prompt_started(mirror_hold);
        if let Some(hook) = self
            .hub
            .prompt_started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            hook(&prompt_id);
        }
        let check = self
            .hub
            .turn_admission
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(check) = check {
            let mut admission_scope = self.turn_ctx.provider_scope.clone();
            if !self.turn_ctx.route_name.is_empty() {
                admission_scope.provider_id = self.turn_ctx.route_name.clone();
            }
            if let Err(message) = check(&admission_scope) {
                let outcome = TurnOutcome::Error { message };
                self.emit_stopped(&prompt_id, &outcome);
                let _ = self
                    .turn_ctx
                    .events
                    .send_turn_ended(&prompt_id.clone(), &outcome);
                drop(execution_permit);
                self.notify_unspawned_admitted_turn_end(
                    request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome.clone());
                self.fail_queue(outcome);
                self.publish_queue_state();
                return false;
            }
        }
        if let Some(taint) = &self.turn_ctx.caller_taint {
            taint.note_turn_started(&prompt_id, !is_synthetic_wake || is_root_bg_wake);
        }
        if is_root_bg_wake {
            self.turn_ctx
                .rewind
                .set_background_wake_anchor(start_input.persisted_prompt_index.or(Some(0)));
        }
        if !is_synthetic_wake {
            if let Some(index) = start_input.persisted_prompt_index {
                self.turn_ctx.rewind.begin_prompt(index);
                if self.turn_ctx.rewind.agents_are_open() {
                    self.turn_ctx
                        .rewind
                        .mark_taint(chat::rewind::CheckpointTaint::Subagent {
                            reason: crate::subagents::SUBAGENT_TAINT_REASON.to_string(),
                        });
                }
            }
        }
        self.spawn_started_turn(
            prompt_id,
            start_input,
            respond_to,
            generation,
            None,
            None,
            is_synthetic_wake,
            execution_permit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_started_turn(
        &mut self,
        prompt_id: String,
        start_input: TurnStart,
        respond_to: oneshot::Sender<TurnOutcome>,
        generation: u64,
        sampling: Option<sampler::TurnSampling>,
        immediate: Option<super::ImmediateTurnOwner>,
        is_synthetic_wake: bool,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> bool {
        if let Ok(mut turn) = self.turn_ctx.current_turn_id.lock() {
            *turn = Some(prompt_id.clone());
        }
        self.turn_ctx
            .pending_approval_guidance
            .begin_turn(&self.turn_ctx.execution_owner_for_turn(&prompt_id));
        self.active_turn_for_drop = Some(prompt_id.clone());
        // A user/agent turn admitted before a deferred wake already has its
        // committed notices. Pending stalls are consumed only on submission.
        if let Some(batch) = &mut self.pending_wake {
            batch.absorb_notices();
        }
        let key = TurnKey {
            prompt_id: prompt_id.clone(),
            generation,
        };
        let cancel = immediate
            .as_ref()
            .map(|owner| owner.token.clone())
            .unwrap_or_default();
        let cancel_policy = immediate
            .as_ref()
            .map(|owner| owner.record_policy.clone())
            .unwrap_or_default();
        let turn_cancel = cancel.child_token();
        let (start_tx, start_rx) = oneshot::channel();
        let (supervisor_join, worker_abort) = spawn_turn_supervisor(
            key.clone(),
            start_input,
            TurnCancel {
                turn: turn_cancel.clone(),
                compact: cancel.clone(),
                record_policy: cancel_policy.clone(),
            },
            self.finished_tx.clone(),
            self.turn_ctx.clone(),
            start_rx,
            sampling,
        );
        self.running = Some(RunningTurn {
            prompt_id,
            key,
            prompt_reply: Some(respond_to),
            cancel,
            turn_cancel,
            cancel_policy,
            _immediate_cancel: immediate,
            supervisor_join,
            worker_abort,
            cancel_acks: Vec::new(),
            turn_cancel_acks: Vec::new(),
            admission_open: true,
            injection_closed: false,
            frozen: None,
            task_handoffs: Vec::new(),
            limit_on_exit: None,
            runtime_generation: self
                .turn_ctx
                .inbox_drainer
                .as_ref()
                .map_or(0, |d| d.runtime_generation()),
            vetoed_through: None,
            pending: None,
            finished_outcome: None,
            is_synthetic_wake,
            execution_permit,
        });
        let _ = start_tx.send(());
        self.phase = CoreTurnPhase::Executing;
        true
    }

    pub(super) async fn start_released_queue(&mut self, start: bool) {
        if self.exclusive_operation_active() {
            return;
        }
        let selected = self.release_selected.take();
        if !start {
            return;
        }
        if let Some(selected) = selected {
            if self.queue_edit_hold.as_deref() != Some(selected.as_str())
                && self.move_queued_to_front(&selected)
            {
                self.start_next_queued().await;
            }
        } else {
            self.maybe_start_next().await;
        }
    }

    /// Every worker end, including cancel, walks the same phase. Native has no
    /// commit queue, so CommittingConfig advances immediately and may start the
    /// next turn. Reliable mode holds that start until ReleaseTurn.
    async fn finish_worker(&mut self, prompt_id: String, start_next: bool) {
        self.phase = CoreTurnPhase::CommittingConfig;
        // Task 17 owns the commit queue. With none, this phase advances.
        self.phase = CoreTurnPhase::Draining;
        if self.turn_ctx.events.is_reliable() && !self.released_turns.remove(&prompt_id) {
            self.holding_release = Some(prompt_id);
            self.release_starts_queue = start_next;
            return;
        }
        self.release_starts_queue = false;
        self.phase = CoreTurnPhase::Idle;
        self.start_released_queue(start_next).await;
    }

    async fn release_turn(&mut self, prompt_id: String) {
        if self.holding_release.as_deref() == Some(prompt_id.as_str()) {
            let start = self.release_starts_queue;
            self.holding_release = None;
            self.release_starts_queue = false;
            self.phase = CoreTurnPhase::Idle;
            self.start_released_queue(start).await;
            self.publish_queue_state();
            return;
        }
        if self
            .running
            .as_ref()
            .is_some_and(|run| run.prompt_id == prompt_id)
            || self.committing_prompt.as_deref() == Some(prompt_id.as_str())
        {
            self.released_turns.insert(prompt_id);
        }
    }

    async fn refresh_live_epoch(&self) {
        if let Ok(epoch) = self.turn_ctx.chat.history_epoch().await {
            self.turn_ctx.events.set_history_epoch(epoch);
        }
    }

    fn finish_turn_diagnostics(&self, prompt_id: &str, outcome: &TurnOutcome) -> StopCause {
        self.turn_ctx.events.turn_stop_log().finish(
            &self.turn_ctx.executor_session_id,
            prompt_id,
            outcome,
        )
    }

    fn emit_stopped(&self, prompt_id: &str, outcome: &TurnOutcome) {
        let fallback = self.finish_turn_diagnostics(prompt_id, outcome);
        let cause = self.turn_ctx.events.take_stop_cause().unwrap_or(fallback);
        let _ = self.turn_ctx.events.send(SessionEvent::Stopped {
            prompt_id: prompt_id.to_string(),
            cause,
        });
    }

    async fn start_next_queued(&mut self) {
        if self.waiting_user
            || self.holding_release.is_some()
            || self.local_hold.is_some()
            || self.exclusive_operation_active()
        {
            return;
        }
        if self.turn_ctx.sampling_blocked {
            self.fail_blocked_queue();
            return;
        }
        if self.queued.front().is_some_and(|row| {
            row.client_submission.is_some() && row.persisted_prompt_index.is_none()
        }) {
            self.client_insert_pending = true;
            return;
        }
        let next = match self.queued.pop_front() {
            Some(next) => next,
            None => return,
        };
        if !turn_request_spans_ok(&next.request) {
            self.queued.push_front(next);
            return;
        }
        if self.queue_edit_hold.as_deref() == Some(next.prompt_id.as_str()) {
            self.queue_edit_hold = None;
        }
        if let Some(index) = next.persisted_prompt_index {
            let started = self.start_turn_input_with_wake_opts(
                next.prompt_id,
                TurnStart {
                    request: next.request,
                    persisted_prompt_index: Some(index),
                },
                next.respond_to,
                None,
                SubagentTurnOpts {
                    execution_permit: next.execution_permit,
                    skill: next.skill,
                },
            );
            if started {
                self.publish_queue_state();
            } else {
                self.publish_queue_state();
                if self.turn_ctx.events.budget_failed() {
                    Box::pin(self.maybe_start_next()).await;
                }
            }
            return;
        }
        if !self
            .start_turn_with_opts(
                next.prompt_id,
                next.request,
                next.respond_to,
                SubagentTurnOpts {
                    execution_permit: next.execution_permit,
                    skill: next.skill,
                },
            )
            .await
        {
            self.publish_queue_state();
            if self.turn_ctx.events.budget_failed() {
                Box::pin(self.maybe_start_next()).await;
            }
        }
    }

    async fn maybe_start_next(&mut self) {
        if self.holding_release.is_some()
            || self.local_hold.is_some()
            || self.waiting_user
            || self.exclusive_operation_active()
        {
            return;
        }
        if self.queue_edit_hold.is_none() && self.running.is_none() {
            if !self.queued.is_empty() {
                self.start_next_queued().await;
            } else {
                self.maybe_trigger_synthetic_wake().await;
            }
        }
    }

    fn max_turns_exhausted(&self) -> bool {
        self.max_turns_exhausted
    }

    pub(super) async fn flush_idle_agent_inbox(&self) -> Result<(), String> {
        if self.running.is_some()
            || self
                .queued
                .iter()
                .any(|row| matches!(row.request, TurnRequest::AgentWake { .. }))
            || self.shutdown_finished
            || self.exit_after_transition
            || self.local_teardown_done
        {
            return Ok(());
        }
        if let Some(drainer) = &self.turn_ctx.inbox_drainer {
            drainer.drain_ready(false, false, "").await?;
        }
        Ok(())
    }

    async fn flush_pending_task_notices_before_user_turn(&mut self) {
        self.drain_task_events();
        self.max_turns_exhausted = false;
        self.coordinator
            .lock()
            .unwrap()
            .set_auto_wake_suppressed(false);
        flush_turn_notices(&self.turn_ctx).await;
    }

    fn steer_insert_index(&self) -> usize {
        let len = self.queued.len();
        let first_plain = self
            .queued
            .iter()
            .position(|row| row.lease_id.is_none() && row.inject_target.is_none());
        let last_leased = self.queued.iter().rposition(|row| row.lease_id.is_some());
        first_plain
            .unwrap_or(len)
            .max(last_leased.map(|index| index + 1).unwrap_or(0))
    }

    async fn accept_skill_prompt(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
        start_if_idle: bool,
    ) {
        let queue_prepared =
            match self.prepare_queue_change(Some((&prompt_id, &request, false, false)), false) {
                Ok(prepared) => prepared,
                Err(()) => {
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            };
        let completion = match self.turn_ctx.events.prepare_completion(&prompt_id) {
            Ok(prepared) => prepared,
            Err(()) => {
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
                return;
            }
        };
        self.commit_queue_change(queue_prepared);
        completion.commit();
        if self.sampler_gate_closed() || !start_if_idle {
            self.enqueue_prompt(prompt_id, request, respond_to, None);
        } else if self.start_turn(prompt_id, request, respond_to).await {
            self.publish_queue_state();
        }
    }

    fn prepare_queued_notice(
        &mut self,
        prompt_id: &str,
        request: &TurnRequest,
        prepared_funding: &mut Option<super::events::PreparedQueueFunding>,
    ) -> Result<super::events::PreparedQueuedNotice, ()> {
        let text = queue_request_parts(request).0;
        let source_bytes =
            std::mem::size_of::<SessionEvent>() + prompt_id.len() + preview_line(text, 80).len();
        let event = SessionEvent::PromptQueued {
            prompt_id: prompt_id.to_owned(),
            preview: first_line_truncated(text, 80),
        };
        self.turn_ctx.events.prepare_queued_notice(
            event,
            source_bytes,
            &mut self.queue_funding,
            prepared_funding,
        )
    }

    fn publish_queued_notice(&mut self, prompt_id: &str, request: &TurnRequest) -> bool {
        let text = queue_request_parts(request).0;
        let bytes =
            std::mem::size_of::<SessionEvent>() + prompt_id.len() + preview_line(text, 80).len();
        let source = match self
            .queue_funding
            .as_ref()
            .map(|funding| funding.workspace.take(1, bytes))
            .transpose()
        {
            Ok(source) => source,
            Err(_) => return false,
        };
        let event = SessionEvent::PromptQueued {
            prompt_id: prompt_id.to_owned(),
            preview: first_line_truncated(text, 80),
        };
        if let Some(source) = source {
            let mut failure = None;
            self.turn_ctx
                .events
                .send_queue_prepaid(
                    event,
                    source,
                    self.queue_funding.as_mut().expect("queue admission"),
                    &mut failure,
                )
                .is_ok()
        } else {
            let _ = self.turn_ctx.events.send(event);
            true
        }
    }

    fn enqueue_prompt(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
        inject_target: Option<TurnKey>,
    ) -> bool {
        self.enqueue_prompt_with_opts(
            prompt_id,
            request,
            respond_to,
            inject_target,
            false,
            SubagentTurnOpts::default(),
        )
    }

    fn enqueue_prompt_with_opts(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
        inject_target: Option<TurnKey>,
        strict_steer: bool,
        opts: SubagentTurnOpts,
    ) -> bool {
        self.enqueue_prompt_with_opts_and_notice(
            prompt_id,
            request,
            respond_to,
            inject_target,
            strict_steer,
            opts,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_prompt_with_opts_and_notice(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
        inject_target: Option<TurnKey>,
        strict_steer: bool,
        mut opts: SubagentTurnOpts,
        prepared_notice: Option<super::events::PreparedQueuedNotice>,
    ) -> bool {
        let has_host_permit = opts.execution_permit.is_some();
        if !turn_request_spans_ok(&request) {
            if let Some(notice) = prepared_notice {
                notice.rollback(self.queue_funding.as_mut());
            }
            let outcome = TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            };
            drop(opts.execution_permit.take());
            self.notify_unspawned_admitted_turn_end(
                &request,
                has_host_permit,
                &prompt_id,
                &outcome,
            );
            let _ = respond_to.send(outcome);
            return false;
        }
        if !strict_steer {
            let notice_ok = if let Some(notice) = prepared_notice {
                notice.send(&self.turn_ctx.events)
            } else if is_user_queued_request(&request) {
                self.publish_queued_notice(&prompt_id, &request)
            } else {
                true
            };
            if !notice_ok {
                let outcome = TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                };
                drop(opts.execution_permit.take());
                self.complete_before_start(&prompt_id, &outcome);
                self.notify_unspawned_admitted_turn_end(
                    &request,
                    has_host_permit,
                    &prompt_id,
                    &outcome,
                );
                let _ = respond_to.send(outcome);
                return false;
            }
        } else if let Some(notice) = prepared_notice {
            notice.rollback(self.queue_funding.as_mut());
        }
        let is_agent_wake = matches!(request, TurnRequest::AgentWake { .. });
        let prompt = QueuedPrompt {
            prompt_id,
            request,
            respond_to,
            inject_target,
            lease_id: None,
            client_submission: None,
            accepted_to: None,
            persisted_prompt_index: None,
            local_only: false,
            release_to_turn: false,
            execution_permit: opts.execution_permit,
            strict_steer,
            skill: opts.skill,
            is_approval_guidance: false,
        };
        if prompt.inject_target.is_some() {
            let index = self.steer_insert_index();
            self.queued.insert(index, prompt);
        } else if !is_agent_wake {
            // Keep real user input ahead of any deferred AgentWake entries.
            let index = self
                .queued
                .iter()
                .position(|row| matches!(row.request, TurnRequest::AgentWake { .. }))
                .unwrap_or(self.queued.len());
            self.queued.insert(index, prompt);
        } else {
            self.queued.push_back(prompt);
        }
        self.publish_queue_state();
        true
    }

    fn enqueue_queued(&mut self, mut prompt: QueuedPrompt) {
        let prepared = match self.prepare_queue_change(
            Some((
                &prompt.prompt_id,
                &prompt.request,
                prompt.local_only,
                prompt.release_to_turn,
            )),
            false,
        ) {
            Ok(prepared) => prepared,
            Err(()) => {
                let rejection = prompt.client_submission.take().map_or(
                    chat::PromptInsertError::NotInserted,
                    ClientSubmission::reject,
                );
                if let Some(accepted) = prompt.accepted_to.take() {
                    let _ = accepted.send(Err(rejection));
                }
                let _ = prompt.respond_to.send(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
                return;
            }
        };
        self.commit_queue_change(prepared);
        if !self.publish_queued_notice(&prompt.prompt_id, &prompt.request) {
            let rejection = prompt.client_submission.take().map_or(
                chat::PromptInsertError::NotInserted,
                ClientSubmission::reject,
            );
            if let Some(accepted) = prompt.accepted_to.take() {
                let _ = accepted.send(Err(rejection));
            }
            let _ = prompt.respond_to.send(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            });
            return;
        }
        if prompt.inject_target.is_some() {
            let index = self.steer_insert_index();
            self.queued.insert(index, prompt);
        } else {
            self.queued.push_back(prompt);
        }
        self.publish_queue_state();
    }

    fn take_queued(&mut self, prompt_id: &str) -> Option<QueuedPrompt> {
        let idx = self
            .queued
            .iter()
            .position(|prompt| prompt.prompt_id == prompt_id)?;
        let taken = self.queued.remove(idx);
        if self.queue_edit_hold.as_deref() == Some(prompt_id) {
            self.queue_edit_hold = None;
        }
        if let Some(run) = self.running.as_mut() {
            if matches!(
                &run.pending,
                Some(PendingTurnTransition::QueueSendNow { prompt_id: selected })
                    if selected == prompt_id
            ) {
                run.pending = Some(PendingTurnTransition::Cancel {
                    drop_queue: false,
                    quiet_drop: false,
                });
            }
        }
        if self.release_selected.as_deref() == Some(prompt_id) {
            self.release_selected = None;
            if self.holding_release.is_some() {
                self.release_starts_queue = self.turn_ctx.resume_queue_after_cancel;
            }
        }
        taken
    }

    async fn queue_remove(&mut self, prompt_id: String) {
        if self.row_is_leased(&prompt_id)
            || !self
                .queued
                .iter()
                .any(|prompt| prompt.prompt_id == prompt_id && is_user_queued(prompt))
        {
            return;
        }
        let was_held = self.queue_edit_hold.as_deref() == Some(prompt_id.as_str());
        if let Some(queued) = self.take_queued(&prompt_id) {
            self.complete_queued(queued, TurnOutcome::Cancelled);
            self.publish_queue_state();
            if was_held {
                self.maybe_start_next().await;
                self.publish_queue_state();
            }
        }
    }

    async fn queue_take(&mut self, prompt_id: String, respond_to: oneshot::Sender<Option<String>>) {
        if self.row_is_leased(&prompt_id)
            || !self
                .queued
                .iter()
                .any(|prompt| prompt.prompt_id == prompt_id && is_user_queued(prompt))
        {
            let _ = respond_to.send(None);
            return;
        }
        let was_held = self.queue_edit_hold.as_deref() == Some(prompt_id.as_str());
        if let Some(queued) = self.take_queued(&prompt_id) {
            let text = queued_text(&queued);
            self.complete_queued(queued, TurnOutcome::Cancelled);
            self.publish_queue_state();
            if was_held {
                self.maybe_start_next().await;
                self.publish_queue_state();
            }
            let _ = respond_to.send(Some(text));
        } else {
            let _ = respond_to.send(None);
        }
    }

    fn queue_reorder(&mut self, prompt_id: String, delta: i32) {
        if self.any_lease_active() {
            return;
        }
        let Some(idx) = self
            .queued
            .iter()
            .position(|prompt| prompt.prompt_id == prompt_id)
        else {
            return;
        };
        if !is_user_queued(&self.queued[idx]) {
            return;
        }
        let step = delta.clamp(-1, 1);
        if step == 0 {
            return;
        }
        let target = idx as i32 + step;
        if target < 0
            || target >= self.queued.len() as i32
            || !is_user_queued(&self.queued[target as usize])
        {
            return;
        }
        let Ok(prepared) = self.prepare_queue_change(None, false) else {
            return;
        };
        self.commit_queue_change(prepared);
        self.queued.swap(idx, target as usize);
        self.publish_queue_state();
    }

    fn move_queued_to_front(&mut self, prompt_id: &str) -> bool {
        let Some(idx) = self
            .queued
            .iter()
            .position(|prompt| prompt.prompt_id == prompt_id)
        else {
            return false;
        };
        if idx != 0 {
            if let Some(item) = self.queued.remove(idx) {
                self.queued.push_front(item);
            }
        }
        true
    }

    async fn queue_interrupt(&mut self, prompt_id: String, expected_target: TurnKey) {
        if !self
            .running
            .as_ref()
            .is_some_and(|run| run.admission_open && run.key == expected_target)
        {
            return;
        }
        let Some(row) = self.queued.iter().find(|row| row.prompt_id == prompt_id) else {
            return;
        };
        if row.strict_steer || row.lease_id.is_some() || !is_user_queued(row) {
            return;
        }
        self.queue_send_now(prompt_id, false).await;
    }

    async fn queue_send_now(&mut self, prompt_id: String, start_if_idle: bool) {
        if self.queue_edit_hold.as_deref() == Some(prompt_id.as_str()) {
            self.queue_edit_hold = None;
        }
        if self.row_is_leased(&prompt_id) {
            return;
        }
        if !self
            .queued
            .iter()
            .any(|prompt| prompt.prompt_id == prompt_id && is_user_queued(prompt))
        {
            return;
        }
        let Ok(prepared) = self.prepare_queue_change(None, false) else {
            return;
        };
        self.commit_queue_change(prepared);
        if self.running.is_some() {
            self.close_admission();
            self.merge_running_pending(PendingTurnTransition::QueueSendNow {
                prompt_id: prompt_id.clone(),
            });
            if !self.has_active_lease_for_running() {
                self.apply_pending_send_now_order();
            }
            self.cancel_running_preserve_compact();
        } else if self.exclusive_operation_active() {
            if self.release_selected.is_none() {
                self.move_queued_to_front(&prompt_id);
                self.release_selected = Some(prompt_id);
                self.publish_queue_state();
            }
        } else if start_if_idle {
            if self.holding_release.is_some() {
                if self.release_selected.is_none() {
                    self.move_queued_to_front(&prompt_id);
                    self.release_selected = Some(prompt_id);
                    self.release_starts_queue = true;
                    self.publish_queue_state();
                }
            } else {
                self.move_queued_to_front(&prompt_id);
                self.start_next_queued().await;
                self.publish_queue_state();
            }
        }
    }

    fn queue_begin_edit(&mut self, prompt_id: String) {
        let exists = self
            .queued
            .iter()
            .any(|prompt| prompt.prompt_id == prompt_id && is_user_queued(prompt));
        if exists && !self.row_is_leased(&prompt_id) {
            self.queue_edit_hold = Some(prompt_id);
            self.input_version = self.input_version.wrapping_add(1);
        }
    }

    async fn queue_abort_edit(&mut self, drain: bool) {
        self.queue_edit_hold = None;
        if drain {
            self.maybe_start_next().await;
        }
        self.publish_queue_state();
    }

    fn release_queue_edit_hold(&mut self, prompt_id: &str) -> bool {
        if self.queue_edit_hold.as_deref() != Some(prompt_id) {
            return false;
        }
        self.queue_edit_hold = None;
        true
    }

    async fn queue_edit(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        mode: QueueEditMode,
    ) {
        let (defer, drain) = match mode {
            QueueEditMode::Preserve { drain } => (false, drain),
            QueueEditMode::Deferred => (true, true),
        };
        let strict = defer
            && self
                .queued
                .iter()
                .any(|row| row.prompt_id == prompt_id && row.strict_steer);
        if strict || self.row_is_leased(&prompt_id) {
            self.release_queue_edit_hold(&prompt_id);
            let _ = self.turn_ctx.events.send(SessionEvent::Notice {
                text: if strict {
                    "a strict steer cannot be deferred".into()
                } else {
                    "queued prompt was steered before the edit could be saved".into()
                },
            });
            self.maybe_start_next().await;
            self.publish_queue_state();
            return;
        }
        if text.trim().is_empty() {
            return;
        }
        if protocol::validate_image_spans(&text, &image_spans).is_err() {
            let _ = self.turn_ctx.events.send(SessionEvent::Notice {
                text: "image attachment state invalid".into(),
            });
            return;
        }
        let candidate = TurnRequest::Prompt {
            text,
            image_spans,
            mention_source: MentionSource::Prompt,
        };
        let prepared =
            match self.prepare_queue_change(Some((&prompt_id, &candidate, false, false)), false) {
                Ok(prepared) => prepared,
                Err(()) => {
                    return;
                }
            };
        let TurnRequest::Prompt {
            text, image_spans, ..
        } = candidate
        else {
            unreachable!()
        };
        self.commit_queue_change(prepared);
        let Some(row) = self
            .queued
            .iter_mut()
            .find(|prompt| prompt.prompt_id == prompt_id && is_user_queued(prompt))
        else {
            let released_hold = self.release_queue_edit_hold(&prompt_id);
            if drain || released_hold {
                self.maybe_start_next().await;
                self.publish_queue_state();
            }
            return;
        };
        match &mut row.request {
            TurnRequest::Prompt {
                text: existing,
                image_spans: spans,
                mention_source,
            } => {
                if let (MentionSource::Skill { argument_start }, Some(skill)) =
                    (mention_source, &row.skill)
                {
                    *argument_start =
                        text.len() - super::mentions::skill_arguments(&skill.name, &text).len();
                }
                *existing = text;
                *spans = image_spans;
            }
            TurnRequest::Skill {
                name,
                args,
                original_input,
                image_spans: spans,
                ..
            } => {
                let command_text = strip_image_spans(&text, &image_spans);
                *args = edited_skill_args(name, &command_text);
                *original_input = text;
                *spans = image_spans;
            }
            TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => {}
        }
        if defer {
            row.inject_target = None;
        }
        self.release_queue_edit_hold(&prompt_id);
        self.publish_queue_state();
        if drain {
            self.maybe_start_next().await;
            self.publish_queue_state();
        }
    }

    fn apply_pending_send_now_order(&mut self) {
        let Some(prompt_id) = self.running.as_ref().and_then(|run| match &run.pending {
            Some(PendingTurnTransition::QueueSendNow { prompt_id }) => Some(prompt_id.clone()),
            _ => None,
        }) else {
            return;
        };
        self.move_queued_to_front(&prompt_id);
        if let Some(key) = self.running.as_ref().map(|run| run.key.clone()) {
            self.clear_target(&key, false);
        }
        self.publish_queue_state();
    }

    // Reliable delivery can hold an admitted child turn behind ReleaseTurn.
    // A human start owns a permit too. Strict steers and root input do not.
    fn queued_subagent_turn(&self, turn_id: &str) -> Option<usize> {
        self.queued.iter().position(|row| {
            row.prompt_id == turn_id
                && (matches!(row.request, TurnRequest::AgentWake { .. })
                    || (matches!(row.request, TurnRequest::Prompt { .. })
                        && row.execution_permit.is_some()
                        && !row.is_approval_guidance))
        })
    }

    fn cancel_queued_subagent_turn(&mut self, index: usize) {
        if let Some(row) = self.queued.remove(index) {
            self.complete_queued(row, TurnOutcome::Cancelled);
            self.publish_queue_state();
        }
    }

    fn has_claimed_wake(&self, turn_id: &str) -> bool {
        self.turn_ctx
            .inbox_drainer
            .as_ref()
            .is_some_and(|drainer| drainer.has_claimed_wake(turn_id))
    }

    // A stop can reach this mailbox before the task dispatching DrainAgentInbox.
    // Retire the claim now. The delayed admission will observe the same stop.
    fn settle_undispatched_wake(&self, turn_id: &str) {
        if let Some(drainer) = &self.turn_ctx.inbox_drainer {
            drainer.on_turn_finished_and_claim_next(turn_id, &TurnOutcome::Cancelled, false, false);
        }
    }

    fn handle_agent_interrupt(
        &mut self,
        turn_id: String,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
        _command_pause: tools::CommandPause,
    ) {
        if let Some(index) = self.queued_subagent_turn(&turn_id) {
            self.cancel_queued_subagent_turn(index);
        } else if self
            .running
            .as_ref()
            .is_some_and(|run| run.prompt_id == turn_id)
        {
            self.handle_cancel(false, false, respond_to);
            return;
        } else if self.cancel_pending_approval_guidance_entries(Some(&turn_id)) {
            self.publish_queue_state();
        } else if self.has_claimed_wake(&turn_id) {
            self.settle_undispatched_wake(&turn_id);
        }
        let _ = respond_to.send(Vec::new());
    }

    fn handle_shutdown_cancel(&mut self, respond_to: oneshot::Sender<Vec<RestoredQueueItem>>) {
        if let Some(run) = &self.running {
            run.cancel_policy.mark_silent();
        }
        self.handle_cancel(true, false, respond_to);
    }

    fn handle_cancel(
        &mut self,
        drop_queue: bool,
        quiet_drop: bool,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
    ) {
        self.coordinator
            .lock()
            .unwrap()
            .set_auto_wake_suppressed(true);
        let quiet_drop = drop_queue && quiet_drop;
        if !drop_queue {
            self.queue_edit_hold = None;
        }
        if self.running.is_none() {
            if self.holding_release.is_some() {
                self.release_selected = None;
                self.release_starts_queue = if drop_queue {
                    false
                } else {
                    self.turn_ctx.resume_queue_after_cancel
                };
            }
            match &self.local_finish {
                Some(LocalFinish::Pending(cancel)) => cancel.cancel(),
                Some(LocalFinish::Published) => {}
                None => self.local_hold = None,
            }
            self.cancel_pending_approval_guidance_entries(None);
            if drop_queue {
                self.begin_cancel_episode(quiet_drop);
                self.drain_cancel_episode(quiet_drop);
                self.publish_queue_state();
                self.cancel_extension_op();
                self.cancel_skills_reload();
                self.cancel_resources_reload(false);
                let _ = respond_to.send(self.finish_cancel_episode());
            } else {
                if self.has_reload_in_flight() {
                    self.release_selected = None;
                }
                self.publish_queue_state();
                self.cancel_extension_op();
                self.cancel_skills_reload();
                self.cancel_resources_reload(true);
                let _ = respond_to.send(Vec::new());
            }
            return;
        }
        self.close_admission();
        if !drop_queue {
            if let Some(run) = self.running.as_mut() {
                if matches!(
                    run.pending,
                    Some(PendingTurnTransition::QueueSendNow { .. })
                ) {
                    run.pending = Some(PendingTurnTransition::Cancel {
                        drop_queue: false,
                        quiet_drop: false,
                    });
                }
            }
        }
        self.merge_running_pending(PendingTurnTransition::Cancel {
            drop_queue,
            quiet_drop,
        });
        if drop_queue {
            self.begin_cancel_episode(quiet_drop);
        }
        if drop_queue && !self.has_active_lease_for_running() {
            self.drain_cancel_episode(quiet_drop);
            self.publish_queue_state();
        }
        if !drop_queue && !self.has_active_lease_for_running() {
            if self.cancel_pending_approval_guidance_entries(None) {
                self.publish_queue_state();
            }
            if let Some(key) = self.running.as_ref().map(|run| run.key.clone()) {
                self.clear_target(&key, false);
            }
        }
        self.cancel_running(respond_to);
    }

    async fn retire_host_followups(
        &mut self,
        turn_id: &str,
        reply: &mut oneshot::Sender<tools::HostCancelOutcome>,
    ) -> Option<usize> {
        let Some(drainer) = &self.turn_ctx.inbox_drainer else {
            return Some(0);
        };
        tokio::select! {
            biased;
            _ = reply.closed() => None,
            count = drainer.interrupt_followups(turn_id) => count,
        }
    }

    async fn handle_cancel_turn(
        &mut self,
        expected_turn_id: Option<String>,
        mut respond_to: oneshot::Sender<tools::HostCancelOutcome>,
    ) {
        if respond_to.is_closed() {
            return;
        }
        if self.shutdown_finished || self.exit_after_transition {
            let _ = respond_to.send(tools::HostCancelOutcome::Failed("session shut down".into()));
            return;
        }
        // Bind the host stop to the actor's actual turn before touching the
        // inbox. A timed-out request still in the mailbox cannot drop later work.
        if let Some(id) = expected_turn_id.as_deref() {
            let queued = self.queued_subagent_turn(id);
            let matches = queued.is_some()
                || self.running.as_ref().is_some_and(|run| run.prompt_id == id)
                || self.has_pending_approval_guidance(Some(id));
            if (!matches && !self.has_claimed_wake(id))
                || self
                    .retire_host_followups(id, &mut respond_to)
                    .await
                    .is_none()
            {
                let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                return;
            }
            if let Some(index) = queued {
                self.cancel_queued_subagent_turn(index);
                let _ = respond_to.send(tools::HostCancelOutcome::Confirmed);
                return;
            }
            if !matches {
                self.settle_undispatched_wake(id);
                let _ = respond_to.send(tools::HostCancelOutcome::Confirmed);
                return;
            }
        }
        let Some(current_prompt_id) = self.running.as_ref().map(|run| run.prompt_id.clone()) else {
            let target = expected_turn_id.as_deref();
            if self.has_pending_approval_guidance(target) {
                self.coordinator
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .set_auto_wake_suppressed(true);
                if self.holding_release.is_some() {
                    self.release_starts_queue = self.turn_ctx.resume_queue_after_cancel;
                }
                self.cancel_pending_approval_guidance_entries(target);
                self.publish_queue_state();
                let _ = respond_to.send(tools::HostCancelOutcome::Confirmed);
            } else {
                let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
            }
            return;
        };
        if expected_turn_id
            .as_deref()
            .is_some_and(|expected| expected != current_prompt_id.as_str())
        {
            let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
            return;
        }
        self.coordinator
            .lock()
            .unwrap()
            .set_auto_wake_suppressed(true);
        self.queue_edit_hold = None;
        self.close_admission();
        if let Some(run) = self.running.as_mut() {
            if matches!(
                run.pending,
                Some(PendingTurnTransition::QueueSendNow { .. })
            ) {
                run.pending = Some(PendingTurnTransition::Cancel {
                    drop_queue: false,
                    quiet_drop: false,
                });
            }
        }
        self.merge_running_pending(PendingTurnTransition::Cancel {
            drop_queue: false,
            quiet_drop: false,
        });
        if !self.has_active_lease_for_running() {
            if let Some(key) = self.running.as_ref().map(|run| run.key.clone()) {
                self.clear_target(&key, false);
            }
        }
        if let Some(run) = self.running.as_mut() {
            run.cancel_policy.mark_record_aborted();
            run.cancel.cancel();
            self.turn_ctx.cancel_active_requests(true);
            self.turn_ctx.bridge.kill_foreground_bash();
            run.turn_cancel_acks.push(respond_to);
        } else {
            let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
            return;
        }
        self.cancel_skills_reload();
        self.cancel_resources_reload(false);
    }

    fn cancel_running(&mut self, respond_to: oneshot::Sender<Vec<RestoredQueueItem>>) {
        if let Some(run) = self.running.as_mut() {
            run.cancel_policy.mark_record_aborted();
            run.cancel.cancel();
            self.turn_ctx.cancel_active_requests(true);
            self.turn_ctx.bridge.kill_foreground_bash();
            run.cancel_acks.push(respond_to);
        } else {
            self.cancel_extension_op();
            self.cancel_skills_reload();
            self.cancel_resources_reload(false);
            let _ = respond_to.send(Vec::new());
            return;
        }
        self.cancel_skills_reload();
        self.cancel_resources_reload(false);
    }

    fn cancel_running_preserve_compact(&mut self) {
        if let Some(run) = self.running.as_mut() {
            run.cancel_policy.mark_record_aborted();
            run.turn_cancel.cancel();
            self.turn_ctx.cancel_active_requests(false);
            self.turn_ctx.bridge.kill_foreground_bash();
        }
        self.cancel_skills_reload();
        self.cancel_resources_reload(false);
    }

    /// Called under the generation-bound inbox lock (or by the sole root
    /// actor). The actor owns local admission exclusively throughout this
    /// synchronous operation. Never enter the tree from either inner lock.
    fn freeze_at_revision(
        ctx: &TurnCtx,
        run: &mut RunningTurn,
        revision: u64,
        observation: &super::tasks::CheckVersion,
        frozen: &Arc<FrozenTurn>,
        exiting: bool,
    ) -> CommitAnswer {
        let coordinator = ctx
            .tasks_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !coordinator.matches_version(observation) {
            return CommitAnswer::Retry;
        }
        let freeze = || {
            if run.key != frozen.key
                || run.frozen.is_some()
                || (!exiting && run.turn_cancel.is_cancelled())
            {
                return CommitAnswer::Interrupted;
            }
            run.injection_closed = true;
            run.admission_open = false;
            run.frozen = Some(frozen.clone());
            CommitAnswer::Committed(frozen.clone())
        };
        ctx.bridge
            .tasks
            .if_revision(revision, freeze)
            .unwrap_or(CommitAnswer::Retry)
    }

    /// An exiting worker cannot consume input. Try an optimistic snapshot
    /// once, then serialize a single cut with admission on conflict.
    fn freeze_worker_exit(
        ctx: &TurnCtx,
        run: &mut RunningTurn,
        candidate: TurnOutcome,
    ) -> Arc<FrozenTurn> {
        if let Some(frozen) = &run.frozen {
            return frozen.clone();
        }
        let key = run.key.clone();
        let visit = |callback: &mut dyn FnMut(InboxProbe)| {
            if let Some(drainer) = &ctx.inbox_drainer {
                drainer.with_turn_exit(&key.prompt_id, callback);
            } else {
                callback(InboxProbe {
                    owner: "/root".into(),
                    ..Default::default()
                });
            }
        };
        let vetoed_through = run.vetoed_through;
        let handoffs = run.task_handoffs.clone();
        let original_stop = run.limit_on_exit;
        let freeze = |owner: Option<&str>, cut: TaskCheckSnapshot| {
            let mut candidate = candidate.clone();
            let report = owner.and_then(|owner| {
                let mut report = cut.report;
                report.handoffs.clone_from(&handoffs);
                report.reason = original_stop;
                if original_stop.is_none()
                    && ctx.finish_policy.blocks()
                    && ctx.events.budget_failed()
                    && !report.unresolved.is_empty()
                {
                    if let TurnOutcome::Error { message } = &mut candidate {
                        let reason = protocol::BackgroundReportReason::ContextLimit;
                        message.push('\n');
                        message.push_str(&background_verification_error(reason));
                        report.reason = Some(reason);
                    }
                }
                report.for_owner(owner).map(Arc::new)
            });
            Arc::new(FrozenTurn {
                key: key.clone(),
                candidate,
                report,
                vetoed_through,
                original_stop,
            })
        };
        let mut probe = None;
        visit(&mut |p| probe = Some(p));
        if let Some(expected) = probe.filter(|p| p.generation == run.runtime_generation) {
            let (revision, cut, observation) = task_cut(ctx);
            let frozen = freeze(Some(&expected.owner), cut);
            visit(&mut |current| {
                if current == expected {
                    let _ =
                        Self::freeze_at_revision(ctx, run, revision, &observation, &frozen, true);
                }
            });
            if let Some(frozen) = &run.frozen {
                return frozen.clone();
            }

            // Exit cannot be vetoed. The registry read is the linearization
            // point while the actor owns local input and the inbox is locked.
            // Lock order: tree -> coordinator -> registry. No I/O or callbacks
            // into the tree; later task transitions belong to the next turn.
            visit(&mut |current| {
                if current.generation == run.runtime_generation {
                    let cut = {
                        let coordinator = ctx
                            .tasks_coordinator
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let (_, owner, records) = ctx.bridge.tasks.versioned_records();
                        coordinator.check_snapshot(owner.as_deref(), &records)
                    };
                    run.injection_closed = true;
                    run.admission_open = false;
                    run.frozen = Some(freeze(Some(&current.owner), cut));
                }
            });
        }
        // A retired generation has no inbox to arbitrate. Never consult the
        // successor's task list or reuse its owner path.
        run.injection_closed = true;
        run.admission_open = false;
        run.frozen
            .get_or_insert_with(|| freeze(None, TaskCheckSnapshot::default()))
            .clone()
    }

    fn finalize_turn(&self, frozen: Arc<FrozenTurn>, outcome: TurnOutcome) -> Arc<FinalizedTurn> {
        if let Some(d) = &self.turn_ctx.inbox_drainer {
            d.finalize_background_turn(frozen, outcome)
        } else {
            Arc::new(FinalizedTurn {
                frozen,
                outcome,
                role_output: None,
            })
        }
    }

    // An approval denial with guidance continues the delegation in the same
    // child. Leave its tasks there and let settlement consume the guidance.
    // Sampling interruptions and pending questions are not worker failures.
    fn abnormal_worker_exit(&self, key: &TurnKey, outcome: &TurnOutcome) -> bool {
        match outcome {
            TurnOutcome::Error { .. } | TurnOutcome::RejectedInteraction { .. } => true,
            TurnOutcome::PermissionDenied => {
                let owner = self.turn_ctx.execution_owner_for_turn(&key.prompt_id);
                self.turn_ctx
                    .pending_approval_guidance
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry
                    .as_ref()
                    .is_none_or(|(stored, _)| stored != &owner)
            }
            _ => false,
        }
    }

    // Errors may escape before the worker reaches its normal boundary (e.g.
    // sampler errors or a panic). The actor still owns admission at this point.
    async fn handoff_failed_worker(&mut self, key: &TurnKey, outcome: &TurnOutcome) {
        use protocol::BackgroundReportReason as Reason;
        let stop = match outcome {
            TurnOutcome::MaxTurnsReached { .. } => Some(Reason::MaxTurns),
            TurnOutcome::StationarityEnded => Some(Reason::Stationarity),
            _ if self.abnormal_worker_exit(key, outcome) => {
                self.running.as_ref().and_then(|run| run.limit_on_exit)
            }
            _ => return,
        };
        let deadline = tokio::time::Instant::now() + tools::SHUTDOWN_BUDGET;
        while self.background_admission(key, &self.turn_ctx.executor_session_id, true) {
            let state = super::background_finish::BackgroundTurnState::new(key.clone());
            let check = BackgroundCheck::finish(&self.turn_ctx, state, 0, outcome.clone(), stop);
            let BackgroundAnswer::Ready(ticket) = self.check_background_submission(check, true)
            else {
                break;
            };
            let Some(transfer) = ticket.transfer.clone() else {
                break;
            };
            match tokio::time::timeout_at(deadline, transfer.prepare()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    transfer.decline();
                    continue;
                }
                Err(_) => break,
            }
            match self.commit_background_submission(ticket, true) {
                CommitAnswer::Transferred(_) => self.publish_task_transfer(&transfer).await,
                CommitAnswer::Deferred | CommitAnswer::Retry
                    if tokio::time::Instant::now() < deadline =>
                {
                    tokio::task::yield_now().await
                }
                _ => break,
            }
        }
    }

    async fn publish_task_transfer(&self, transfer: &tools::TransferReservation) {
        for attempt in 0..2 {
            if transfer.publish().await.is_ok() {
                return;
            }
            if attempt == 0 {
                tokio::task::yield_now().await;
            }
        }
        let _=self.turn_ctx.events.send(SessionEvent::Notice {
            text:format!("Task handoff {} committed. Durable publication failed twice. Check the current owner in /tasks.",transfer.commit_id),
        });
    }

    async fn handle_turn_finished(&mut self, finished: TurnFinished) -> bool {
        let TurnFinished {
            key,
            outcome,
            worker_error,
            checkpoint_error,
        } = finished;
        let Some(run) = self.running.as_ref() else {
            return false;
        };
        if run.key != key || run.finished_outcome.is_some() {
            return false;
        }
        if self.turn_ctx.finish_policy == tools::FinishPolicy::ChildBlock
            && run.frozen.is_none()
            && run.pending.is_none()
        {
            if matches!(outcome, TurnOutcome::PermissionDenied) {
                // Seal this owner's guidance before selecting the exit path.
                self.turn_ctx
                    .pending_approval_guidance
                    .close_turn(&self.turn_ctx.execution_owner_for_turn(&key.prompt_id));
            }
            self.handoff_failed_worker(&key, &outcome).await;
        }
        self.drain_task_events();
        let run = self
            .running
            .as_mut()
            .expect("matching running turn checked above");
        let was_open = run.admission_open;
        // A buffered retention reply is checked before the user-visible row is
        // persisted. Only acknowledge it when that write also succeeded.
        if let Some(frozen) = &run.frozen {
            if let Some(report) = frozen
                .report
                .as_ref()
                .filter(|r| !r.retained_task_ids.is_empty())
            {
                if matches!(&outcome, TurnOutcome::Completed { .. })
                    && worker_error.is_none()
                    && checkpoint_error.is_none()
                {
                    self.turn_ctx
                        .bridge
                        .tasks
                        .mark_retained(&report.retained_task_ids);
                } else {
                    let mut failed = (**report).clone();
                    failed.retained_task_ids.clear();
                    failed.reason = Some(protocol::BackgroundReportReason::DeliveryError);
                    let candidate = match &outcome {
                        TurnOutcome::Completed { .. } => TurnOutcome::Error {
                            message: "Retention reply could not be persisted".into(),
                        },
                        _ => outcome.clone(),
                    };
                    run.frozen = Some(Arc::new(FrozenTurn {
                        key: frozen.key.clone(),
                        candidate,
                        report: Some(Arc::new(failed)),
                        vetoed_through: frozen.vetoed_through,
                        original_stop: frozen.original_stop,
                    }));
                }
            }
        }
        let frozen = Self::freeze_worker_exit(&self.turn_ctx, run, outcome);
        if was_open {
            self.publish_queue_state();
        }
        let mut outcome = frozen.candidate.clone();
        for error in worker_error.into_iter().chain(checkpoint_error) {
            if frozen
                .report
                .as_ref()
                .is_some_and(|report| !report.handoffs.is_empty())
            {
                // The owner's obligations have already changed. Surface a
                // late maintenance failure without rewriting that decision.
                tracing::warn!(%error,"post-handoff finalization failed");
                let _ = self.turn_ctx.events.send(SessionEvent::Notice {
                    text: format!(
                        "Task handoff committed. Turn cleanup reported an error: {error}"
                    ),
                });
                continue;
            }
            match &mut outcome {
                TurnOutcome::Completed { .. } | TurnOutcome::Empty => {
                    outcome = TurnOutcome::Error { message: error }
                }
                TurnOutcome::Error { message } if *message != error => {
                    message.push('\n');
                    message.push_str(&error);
                }
                _ => tracing::warn!(%error,"turn cleanup diagnostic"),
            }
        }
        let kind = if matches!(
            outcome,
            TurnOutcome::Error { .. } | TurnOutcome::RejectedInteraction { .. }
        ) {
            PendingTurnTransition::TerminalError
        } else {
            PendingTurnTransition::Finish
        };
        self.merge_running_pending(kind);
        if let Some(run) = self.running.as_mut() {
            run.finished_outcome = Some(outcome);
        }
        self.complete_running_if_ready().await
    }

    async fn complete_running_if_ready(&mut self) -> bool {
        if !self.ready_to_complete_running() {
            return false;
        }
        self.complete_running_turn().await
    }

    async fn take_boundary_guidance_and_collect_controls(
        &mut self,
        settled_prompt_id: &str,
        settled_owner: &protocol::ExecutionOwner,
        pending: &PendingTurnTransition,
        outcome: &TurnOutcome,
    ) -> (Vec<SessionCommand>, Option<String>, bool, bool) {
        let mut block_guidance = self.settlement_cancel.is_some()
            || self.exit_after_transition
            || self.shutdown_finished
            || !self.shutdown_replies.is_empty()
            || !self.shutdown_with_report_replies.is_empty()
            || self.delete_reply.is_some()
            || matches!(
                pending,
                PendingTurnTransition::Cancel { .. }
                    | PendingTurnTransition::Shutdown
                    | PendingTurnTransition::Delete
            );
        let mut drop_queue_from_cancel = matches!(
            pending,
            PendingTurnTransition::Cancel {
                drop_queue: true,
                ..
            }
        ) || (self.settlement_cancel == Some(true));
        let mut cancel_seen_at_settlement = self.settlement_cancel.is_some();

        let mut boundary = std::mem::take(&mut self.deferred);
        let mailbox_len = self.mailbox.len();
        for _ in 0..mailbox_len {
            match self.mailbox.try_recv() {
                Ok(command) => boundary.push_back(command),
                Err(_) => break,
            }
        }
        let mut controls = Vec::new();
        for command in boundary {
            match command {
                SessionCommand::CancelForShutdown { .. } => {
                    block_guidance = true;
                    cancel_seen_at_settlement = true;
                    drop_queue_from_cancel = true;
                    controls.push(command);
                }
                SessionCommand::Cancel { drop_queue, .. } => {
                    block_guidance = true;
                    cancel_seen_at_settlement = true;
                    if drop_queue {
                        drop_queue_from_cancel = true;
                    }
                    controls.push(command);
                }
                SessionCommand::InterruptAgent { ref turn_id, .. } => {
                    if turn_id == settled_prompt_id {
                        block_guidance = true;
                        cancel_seen_at_settlement = true;
                    }
                    controls.push(command);
                }
                SessionCommand::CancelTurn {
                    expected_turn_id,
                    mut respond_to,
                } => {
                    let matches_settled = expected_turn_id
                        .as_deref()
                        .is_none_or(|expected| expected == settled_prompt_id);
                    let mut dropped = 0;
                    if matches_settled {
                        // T1 is out of self.running, but still owns the tree slot.
                        // Retire its inbox before TurnEnded can release that slot
                        // or claim T2. Preserve the worker's actual outcome.
                        if let Some(id) = expected_turn_id.as_deref() {
                            let Some(count) = self.retire_host_followups(id, &mut respond_to).await
                            else {
                                let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                                continue;
                            };
                            dropped = count;
                        }
                        block_guidance = true;
                        cancel_seen_at_settlement = true;
                        self.coordinator
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .set_auto_wake_suppressed(true);
                        self.queue_edit_hold = None;
                    }
                    if dropped > 0 {
                        let _ = respond_to.send(tools::HostCancelOutcome::Confirmed);
                    } else {
                        controls.push(SessionCommand::CancelTurn {
                            expected_turn_id,
                            respond_to,
                        });
                    }
                }
                SessionCommand::Shutdown
                | SessionCommand::ConfirmShutdown { .. }
                | SessionCommand::ConfirmShutdownWithReport { .. }
                | SessionCommand::Delete { .. } => {
                    block_guidance = true;
                    controls.push(command);
                }
                other => self.deferred.push_back(other),
            }
        }

        let guidance = if !block_guidance && matches!(outcome, TurnOutcome::PermissionDenied) {
            self.turn_ctx.pending_approval_guidance.take(settled_owner)
        } else {
            self.turn_ctx
                .pending_approval_guidance
                .clear_turn(settled_owner);
            None
        };
        (
            controls,
            guidance,
            cancel_seen_at_settlement,
            drop_queue_from_cancel,
        )
    }

    async fn apply_boundary_controls(&mut self, controls: Vec<SessionCommand>) {
        for command in controls {
            match command {
                SessionCommand::CancelForShutdown { respond_to } => {
                    self.handle_shutdown_cancel(respond_to);
                }
                SessionCommand::Cancel {
                    drop_queue,
                    quiet_drop,
                    respond_to,
                } => {
                    self.handle_cancel(drop_queue, quiet_drop, respond_to);
                }
                SessionCommand::InterruptAgent {
                    command_pause,
                    turn_id,
                    respond_to,
                } => {
                    self.handle_agent_interrupt(turn_id, respond_to, command_pause);
                }
                SessionCommand::CancelTurn {
                    expected_turn_id,
                    respond_to,
                } => {
                    self.handle_cancel_turn(expected_turn_id, respond_to).await;
                }
                SessionCommand::Shutdown => {
                    self.exit_after_transition = true;
                    self.turn_ctx.bridge.tasks.close_admissions();
                    self.fail_queue(TurnOutcome::Cancelled);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    self.exit_after_transition = true;
                    self.turn_ctx.bridge.tasks.close_admissions();
                    self.note_shutdown_reply(respond_to);
                    self.fail_queue(TurnOutcome::Cancelled);
                }
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    self.exit_after_transition = true;
                    self.turn_ctx.bridge.tasks.close_admissions();
                    self.note_shutdown_with_report_reply(respond_to);
                    self.fail_queue(TurnOutcome::Cancelled);
                }
                SessionCommand::Delete { respond_to } => {
                    self.exit_after_transition = true;
                    self.turn_ctx.bridge.tasks.close_admissions();
                    if self.delete_reply.is_none() {
                        self.delete_reply = Some(respond_to);
                    } else {
                        let _ = respond_to.send(Err("session delete already in progress".into()));
                    }
                    self.fail_queue(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
    }

    async fn dispatch_approval_guidance(
        &mut self,
        settled_prompt_id: String,
        guidance_text: String,
        old_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
        pause_queue: bool,
        handoff: Option<(String, SubagentTurnOpts)>,
    ) -> bool {
        let (guidance_prompt_id, mut opts) = match handoff {
            Some((turn_id, opts)) => (turn_id, opts),
            None => (
                uuid::Uuid::now_v7().to_string(),
                SubagentTurnOpts::default(),
            ),
        };
        let has_host_permit = opts.execution_permit.is_some();
        let request = TurnRequest::Prompt {
            text: guidance_text,
            image_spans: Vec::new(),
            mention_source: MentionSource::Disabled,
        };
        let prepared = match self
            .prepare_queue_change(Some((&guidance_prompt_id, &request, false, false)), false)
        {
            Ok(queue_prepared) => {
                match self.turn_ctx.events.prepare_completion(&guidance_prompt_id) {
                    Ok(completion) => Some((queue_prepared, completion)),
                    Err(()) => None,
                }
            }
            Err(()) => None,
        };
        let Some((queue_prepared, completion)) = prepared else {
            drop(opts.execution_permit.take());
            if has_host_permit {
                let outcome = TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                };
                self.notify_unspawned_admitted_turn_end(
                    &request,
                    true,
                    &guidance_prompt_id,
                    &outcome,
                );
            }
            drop(old_permit);
            self.finish_worker(settled_prompt_id, !pause_queue).await;
            self.publish_queue_state();
            return false;
        };
        completion.commit();
        self.commit_queue_change(queue_prepared);
        let (dummy_tx, _) = oneshot::channel();
        let reliable = self.turn_ctx.events.is_reliable();
        let already_released = reliable && self.released_turns.remove(&settled_prompt_id);
        if reliable && !already_released {
            let _ = self.publish_queued_notice(&guidance_prompt_id, &request);
            self.queued.push_front(QueuedPrompt {
                prompt_id: guidance_prompt_id.clone(),
                request,
                respond_to: dummy_tx,
                inject_target: None,
                lease_id: None,
                client_submission: None,
                accepted_to: None,
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
                execution_permit: opts.execution_permit.take(),
                strict_steer: false,
                skill: None,
                is_approval_guidance: true,
            });
            self.release_selected = Some(guidance_prompt_id);
            drop(old_permit);
            self.finish_worker(settled_prompt_id, true).await;
            self.publish_queue_state();
            return false;
        }
        self.drain_task_events();
        let started = self
            .start_turn_with_opts(guidance_prompt_id, request, dummy_tx, opts)
            .await;
        drop(old_permit);
        if !started && self.running.is_none() {
            if already_released {
                self.released_turns.insert(settled_prompt_id.clone());
            }
            self.finish_worker(settled_prompt_id, !pause_queue).await;
        }
        self.publish_queue_state();
        false
    }

    async fn complete_running_turn(&mut self) -> bool {
        // Started events queued by this turn must retain its prompt anchor.
        self.drain_task_events();
        self.settlement_cancel = None;
        let Some(mut run) = self.running.take() else {
            return false;
        };
        let old_permit = run.execution_permit.take();
        if let Ok(mut turn) = self.turn_ctx.current_turn_id.lock() {
            if turn.as_deref() == Some(run.prompt_id.as_str()) {
                *turn = None;
            }
        }
        let settled_owner = self.turn_ctx.execution_owner_for_turn(&run.prompt_id);
        self.turn_ctx
            .pending_approval_guidance
            .close_turn(&settled_owner);
        if let Some(taint) = &self.turn_ctx.caller_taint {
            taint.note_turn_finished(&run.prompt_id);
        }
        let pending = run.pending.unwrap_or(PendingTurnTransition::Finish);
        let outcome = Self::reject_steered_turn_ended(
            run.finished_outcome
                .take()
                .unwrap_or(TurnOutcome::Cancelled),
        );
        match &pending {
            PendingTurnTransition::Cancel {
                drop_queue: true,
                quiet_drop,
            } => {
                self.drain_cancel_episode(*quiet_drop);
            }
            PendingTurnTransition::Shutdown | PendingTurnTransition::Delete => {
                self.fail_queue(TurnOutcome::Cancelled);
            }
            PendingTurnTransition::QueueSendNow { prompt_id } => {
                self.move_queued_to_front(prompt_id);
                self.clear_target(&run.key, false);
            }
            PendingTurnTransition::Cancel {
                drop_queue: false, ..
            }
            | PendingTurnTransition::TerminalError => {
                self.clear_target(&run.key, false);
            }
            PendingTurnTransition::Finish => {
                self.clear_target(&run.key, !matches!(outcome, TurnOutcome::Cancelled));
            }
        }
        // The unconsumed tool result in history is the durable question.
        let pause_queue = matches!(outcome, TurnOutcome::WaitingUser { .. });
        if pause_queue {
            self.waiting_user = true;
        }
        let frozen = run
            .frozen
            .take()
            .expect("finished outcome always follows turn closure");
        // The report and candidate were committed before cleanup. Only
        // enrich the published failure with the subsequent registry facts.
        let mut outcome = outcome;
        let hard_limit = matches!(
            frozen.original_stop,
            Some(
                protocol::BackgroundReportReason::MaxTurns
                    | protocol::BackgroundReportReason::Stationarity
            )
        ) || matches!(
            outcome,
            TurnOutcome::MaxTurnsReached { .. } | TurnOutcome::StationarityEnded
        );
        let child_error = self.turn_ctx.finish_policy == tools::FinishPolicy::ChildBlock
            && self.abnormal_worker_exit(&frozen.key, &frozen.candidate);
        if (hard_limit || child_error)
            && !self.exit_after_transition
            && matches!(
                pending,
                PendingTurnTransition::TerminalError | PendingTurnTransition::Finish
            )
        {
            let tasks = &self.turn_ctx.bridge.tasks;
            let cleanup = if hard_limit {
                tasks
                    .cleanup_turn(
                        &self.turn_ctx.executor_session_id,
                        &frozen.key.prompt_id,
                        frozen.key.generation,
                        tools::SHUTDOWN_BUDGET,
                    )
                    .await
            } else {
                tasks
                    .cleanup_owner(&self.turn_ctx.executor_session_id, tools::SHUTDOWN_BUDGET)
                    .await
            };
            if let (Some(report), TurnOutcome::Error { message }) = (&frozen.report, &mut outcome) {
                for entry in &report.unresolved {
                    // Never override the deadline evidence frozen at the cut
                    // with a late cleanup result, or print it a second time.
                    if report.reason == Some(protocol::BackgroundReportReason::DeliveryError)
                        && (entry.cleanup_unconfirmed
                            || entry.phase == Some(protocol::BackgroundReportPhase::Terminal))
                    {
                        continue;
                    }
                    let record = tasks.record_snapshot(&entry.task_id);
                    let timed_out = cleanup.timed_out
                        && cleanup
                            .cleanup_unconfirmed_task_ids
                            .contains(&entry.task_id)
                        && record
                            .as_ref()
                            .is_none_or(|snap| snap.phase != tools::TaskPhase::Terminal);
                    super::background_finish::append_unverified(
                        message,
                        &entry.task_id,
                        record.as_ref(),
                        timed_out,
                    );
                }
            }
        }
        let finalized = self.finalize_turn(frozen, outcome);
        let outcome = finalized.outcome.clone();
        if !run.is_synthetic_wake {
            use chat::LastTurn;
            let summary = match &outcome {
                TurnOutcome::Completed { final_text } if !final_text.trim().is_empty() => {
                    LastTurn::Replied
                }
                TurnOutcome::Cancelled => LastTurn::Cancelled,
                TurnOutcome::PermissionDenied => LastTurn::Denied,
                TurnOutcome::WaitingUser { .. } => LastTurn::Waiting,
                TurnOutcome::Error { .. } | TurnOutcome::RejectedInteraction { .. } => {
                    LastTurn::Failed
                }
                TurnOutcome::StationarityEnded | TurnOutcome::MaxTurnsReached { .. } => {
                    LastTurn::Interrupted
                }
                TurnOutcome::Completed { .. }
                | TurnOutcome::Empty
                | TurnOutcome::Steered { .. } => LastTurn::NoFinalReply,
            };
            if let Err(error) = self
                .turn_ctx
                .chat
                .record_turn_outcome(&run.prompt_id, summary)
                .await
            {
                tracing::warn!(%error, "could not save the last turn outcome");
            }
        }
        self.turn_ctx.emit_usage().await;
        await_inject_pause(&self.turn_ctx, InjectPausePoint::Usage).await;
        self.phase = CoreTurnPhase::CommittingConfig;
        self.committing_prompt = Some(run.prompt_id.clone());
        // Submissions queued during the completion await still belong to the
        // cancelling episode; absorb them before moving mailbox commands away.
        self.absorb_mailbox_submits_during_episode();
        let mut boundary_commands = std::mem::take(&mut self.deferred);
        let count = self.mailbox.len();
        for _ in 0..count {
            if let Ok(command) = self.mailbox.try_recv() {
                boundary_commands.push_back(command);
            }
        }
        for command in boundary_commands {
            match command {
                SessionCommand::SubmitConfig {
                    change,
                    cancel,
                    respond_to,
                } => self
                    .config_queue
                    .push_back(super::config_commit::PendingConfig {
                        change,
                        cancel,
                        reply: respond_to,
                    }),
                SessionCommand::ReplaceRoutes {
                    routes,
                    default_thinking_level,
                    origins,
                    respond_to,
                } => {
                    let _ = respond_to.send(
                        self.replace_route_catalog(routes, default_thinking_level, origins)
                            .await,
                    );
                }
                SessionCommand::SetSmallModel {
                    small_model,
                    respond_to,
                } => {
                    let _ = respond_to.send(self.apply_set_small_model(small_model));
                }
                other => self.deferred.push_back(other),
            }
        }
        self.commit_pending_config().await;
        self.committing_prompt = None;
        let (boundary_controls, guidance_prompt, cancel_seen_at_settlement, drop_queue_from_cancel) =
            self.take_boundary_guidance_and_collect_controls(
                &run.prompt_id,
                &settled_owner,
                &pending,
                &outcome,
            )
            .await;
        // Perform child-session turn handoff atomically BEFORE publishing `TurnEnded` so
        // `handle_child_event` -> `route_turn_terminal_shared` cannot race ahead and deliver
        // an early `PermissionDenied` failure to the parent.
        let guidance_handoff = if guidance_prompt.is_some() {
            match &self.turn_ctx.inbox_drainer {
                Some(drainer) => drainer.on_turn_denied_with_guidance(&run.prompt_id),
                None => GuidanceHandoff::NotNeeded,
            }
        } else {
            GuidanceHandoff::NotNeeded
        };
        self.emit_stopped(&run.prompt_id, &outcome);
        let _ = self.turn_ctx.events.send_turn_ended_with_report(
            &run.prompt_id,
            &outcome,
            finalized.frozen.report.clone(),
        );
        if matches!(outcome, TurnOutcome::MaxTurnsReached { .. })
            || matches!(outcome, TurnOutcome::Error { .. })
                && finalized.frozen.original_stop
                    == Some(protocol::BackgroundReportReason::MaxTurns)
        {
            self.max_turns_exhausted = true;
        }
        if let Some(reply) = run.prompt_reply.take() {
            let _ = reply.send(outcome.clone());
        }
        let turn_cancel_outcome = if matches!(
            pending,
            PendingTurnTransition::Shutdown | PendingTurnTransition::Delete
        ) || self.exit_after_transition
        {
            tools::HostCancelOutcome::Failed(super::SHUTDOWN_TURN_ERROR.into())
        } else if matches!(outcome, TurnOutcome::Cancelled) {
            tools::HostCancelOutcome::Confirmed
        } else {
            tools::HostCancelOutcome::StaleOrIdle
        };
        self.ack_finished_cancel_episode(
            &mut run.cancel_acks,
            &mut run.turn_cancel_acks,
            turn_cancel_outcome,
        );
        self.apply_boundary_controls(boundary_controls).await;
        let allow_chain = guidance_prompt.is_none()
            && !self.exit_after_transition
            && !self.turn_ctx.sampling_blocked
            && self.queue_edit_hold.is_none()
            && self.queued.is_empty()
            && !drop_queue_from_cancel
            && (!cancel_seen_at_settlement || self.turn_ctx.resume_queue_after_cancel)
            && match &pending {
                PendingTurnTransition::Shutdown
                | PendingTurnTransition::Delete
                | PendingTurnTransition::QueueSendNow { .. } => false,
                PendingTurnTransition::Cancel { drop_queue, .. } => {
                    !*drop_queue && self.turn_ctx.resume_queue_after_cancel
                }
                PendingTurnTransition::Finish | PendingTurnTransition::TerminalError => true,
            };
        let drop_followups = self.exit_after_transition
            || drop_queue_from_cancel
            || matches!(
                &pending,
                PendingTurnTransition::Shutdown
                    | PendingTurnTransition::Delete
                    | PendingTurnTransition::Cancel {
                        drop_queue: true,
                        ..
                    }
            );
        self.emit_turn_ended_hook(&run.prompt_id, &outcome);
        let chained_next = self.turn_ctx.inbox_drainer.as_ref().and_then(|drainer| {
            if matches!(guidance_handoff, GuidanceHandoff::Handoff(_)) {
                None
            } else {
                drainer.on_turn_finished_and_claim_next(
                    &run.prompt_id,
                    &outcome,
                    allow_chain,
                    drop_followups,
                )
            }
        });
        if self.active_turn_for_drop.as_deref() == Some(run.prompt_id.as_str()) {
            self.active_turn_for_drop = None;
        }
        if matches!(
            pending,
            PendingTurnTransition::Shutdown | PendingTurnTransition::Delete
        ) || self.exit_after_transition
        {
            if let GuidanceHandoff::Handoff(next) = guidance_handoff {
                let shutdown_outcome = TurnOutcome::Cancelled;
                self.notify_unspawned_admitted_turn_end(
                    &TurnRequest::Prompt {
                        text: String::new(),
                        image_spans: Vec::new(),
                        mention_source: MentionSource::Disabled,
                    },
                    next.execution_permit.is_some(),
                    &next.turn_id,
                    &shutdown_outcome,
                );
                drop(next.execution_permit);
            }
            drop(old_permit);
            return self.shutdown_session().await;
        }
        self.flush_pending_skills_reload();
        if let Some(guidance_text) = guidance_prompt {
            match guidance_handoff {
                GuidanceHandoff::Handoff(next) => {
                    let opts = SubagentTurnOpts {
                        execution_permit: next.execution_permit,
                        skill: None,
                    };
                    return self
                        .dispatch_approval_guidance(
                            run.prompt_id.clone(),
                            guidance_text,
                            old_permit,
                            pause_queue,
                            Some((next.turn_id, opts)),
                        )
                        .await;
                }
                GuidanceHandoff::NotNeeded => {
                    return self
                        .dispatch_approval_guidance(
                            run.prompt_id.clone(),
                            guidance_text,
                            old_permit,
                            pause_queue,
                            None,
                        )
                        .await;
                }
                GuidanceHandoff::Blocked => {}
            }
        }
        if let Some(next) = chained_next {
            let turn_id = next.turn_id.clone();
            let request = TurnRequest::AgentWake {
                turn_id: next.turn_id,
                origin_message_id: next.origin_message_id,
                execution_permit: next.execution_permit,
            };
            let (dummy_tx, _) = oneshot::channel();
            let queue_prepared =
                match self.prepare_queue_change(Some((&turn_id, &request, false, false)), false) {
                    Ok(prepared) => prepared,
                    Err(()) => {
                        let outcome = TurnOutcome::Error {
                            message: "content budget exceeded".into(),
                        };
                        self.notify_unspawned_agent_wake_end(&request, &turn_id, &outcome);
                        drop(old_permit);
                        self.finish_worker(run.prompt_id.clone(), !pause_queue)
                            .await;
                        return false;
                    }
                };
            if self.turn_ctx.events.is_reliable() {
                match self.turn_ctx.events.prepare_completion(&turn_id) {
                    Ok(prepared) => prepared.commit(),
                    Err(()) => {
                        let outcome = TurnOutcome::Error {
                            message: "content budget exceeded".into(),
                        };
                        self.notify_unspawned_agent_wake_end(&request, &turn_id, &outcome);
                        drop(old_permit);
                        self.finish_worker(run.prompt_id.clone(), !pause_queue)
                            .await;
                        return false;
                    }
                }
                self.commit_queue_change(queue_prepared);
                if !self.released_turns.remove(&run.prompt_id) {
                    let _ = self.enqueue_prompt(turn_id, request, dummy_tx, None);
                    drop(old_permit);
                    self.finish_worker(run.prompt_id.clone(), true).await;
                    return false;
                }
            } else {
                self.commit_queue_change(queue_prepared);
            }
            self.drain_task_events();
            self.start_turn_input(
                turn_id,
                TurnStart {
                    request,
                    persisted_prompt_index: None,
                },
                dummy_tx,
            );
            drop(old_permit);
            self.publish_queue_state();
            return false;
        }
        drop(old_permit);
        if cancel_seen_at_settlement {
            let start_next =
                !drop_queue_from_cancel && !pause_queue && self.turn_ctx.resume_queue_after_cancel;
            self.finish_worker(run.prompt_id.clone(), start_next).await;
        } else {
            match pending {
                PendingTurnTransition::QueueSendNow { prompt_id } => {
                    self.release_selected = Some(prompt_id);
                    self.finish_worker(run.prompt_id.clone(), true).await;
                }
                PendingTurnTransition::Finish | PendingTurnTransition::TerminalError => {
                    self.finish_worker(run.prompt_id.clone(), !pause_queue)
                        .await;
                }
                PendingTurnTransition::Cancel {
                    drop_queue: false, ..
                } => {
                    self.finish_worker(
                        run.prompt_id.clone(),
                        self.turn_ctx.resume_queue_after_cancel,
                    )
                    .await;
                }
                PendingTurnTransition::Cancel {
                    drop_queue: true, ..
                } => {
                    self.finish_worker(run.prompt_id.clone(), false).await;
                }
                PendingTurnTransition::Shutdown | PendingTurnTransition::Delete => {}
            }
        }
        if self.running.is_none()
            && self.queued.is_empty()
            && !self.exclusive_operation_active()
            && !self.has_reload_in_flight()
            && self.turn_ctx.extensions.skills_dirty()
        {
            self.spawn_idle_skills_dirty_refresh();
        }
        self.publish_queue_state();
        false
    }

    async fn begin_shutdown_or_delete(
        &mut self,
        delete_reply: Option<oneshot::Sender<Result<(), String>>>,
    ) -> bool {
        self.turn_ctx.bridge.tasks.close_admissions();
        let incoming = if delete_reply.is_some() {
            PendingTurnTransition::Delete
        } else {
            PendingTurnTransition::Shutdown
        };
        if self.has_active_lease_for_running()
            || self.running.as_ref().is_some_and(|r| r.frozen.is_some())
        {
            self.close_admission();
            self.merge_running_pending(incoming);
            if let Some(reply) = delete_reply {
                self.delete_reply = Some(reply);
            }
            self.exit_after_transition = true;
            self.signal_cancel_worker();
            return false;
        }
        if let Some(reply) = delete_reply {
            self.delete_reply = Some(reply);
        }
        self.shutdown_session().await
    }

    async fn shutdown_running(&mut self) {
        let Some(mut run) = self.running.take() else {
            return;
        };
        let old_permit = run.execution_permit.take();
        if let Ok(mut turn) = self.turn_ctx.current_turn_id.lock() {
            if turn.as_deref() == Some(run.prompt_id.as_str()) {
                *turn = None;
            }
        }
        self.turn_ctx
            .pending_approval_guidance
            .clear_turn(&self.turn_ctx.execution_owner_for_turn(&run.prompt_id));
        if let Some(taint) = &self.turn_ctx.caller_taint {
            taint.note_turn_finished(&run.prompt_id);
        }
        run.cancel_policy.mark_silent();
        run.cancel.cancel();
        self.turn_ctx.cancel_active_requests(true);
        self.turn_ctx.bridge.kill_foreground_bash();
        let defer_abort = self
            .active_leases
            .values()
            .any(|lease| lease.target == run.key);
        if !defer_abort {
            run.worker_abort.abort();
            run.supervisor_join.abort();
        }
        let _ = (&mut run.supervisor_join).await;
        let _ = self.turn_ctx.rewind.finalize().await;
        let outcome = TurnOutcome::Error {
            message: super::SHUTDOWN_TURN_ERROR.into(),
        };
        let frozen = Self::freeze_worker_exit(&self.turn_ctx, &mut run, outcome.clone());
        let finalized = self.finalize_turn(frozen, outcome);
        let outcome = finalized.outcome.clone();
        self.turn_ctx.emit_usage().await;
        self.emit_stopped(&run.prompt_id, &outcome);
        let _ = self.turn_ctx.events.send_turn_ended_with_report(
            &run.prompt_id,
            &outcome,
            finalized.frozen.report.clone(),
        );
        if let Some(reply) = run.prompt_reply.take() {
            let _ = reply.send(outcome.clone());
        }
        self.ack_finished_cancel_episode(
            &mut run.cancel_acks,
            &mut run.turn_cancel_acks,
            tools::HostCancelOutcome::Failed(super::SHUTDOWN_TURN_ERROR.into()),
        );
        self.emit_turn_ended_hook(&run.prompt_id, &outcome);
        if let Some(drainer) = &self.turn_ctx.inbox_drainer {
            let _ = drainer.on_turn_finished_and_claim_next(&run.prompt_id, &outcome, false, true);
        }
        if self.active_turn_for_drop.as_deref() == Some(run.prompt_id.as_str()) {
            self.active_turn_for_drop = None;
        }
        drop(old_permit);
    }

    fn note_shutdown_reply(&mut self, respond_to: oneshot::Sender<Result<(), String>>) {
        if self.shutdown_finished {
            let res = self
                .shutdown_report
                .as_ref()
                .map(|r| r.as_ref().map(|_| ()).map_err(|e| e.clone()))
                .unwrap_or(Ok(()));
            let _ = respond_to.send(res);
            return;
        }
        self.shutdown_replies.push(respond_to);
    }

    fn note_shutdown_with_report_reply(
        &mut self,
        respond_to: oneshot::Sender<Result<tools::ShutdownCleanupReport, String>>,
    ) {
        if self.shutdown_finished {
            let res = self
                .shutdown_report
                .clone()
                .unwrap_or_else(|| Ok(tools::ShutdownCleanupReport::default()));
            let _ = respond_to.send(res);
            return;
        }
        self.shutdown_with_report_replies.push(respond_to);
    }

    fn answer_snapshot(&self, respond_to: oneshot::Sender<Result<ChildSessionConfig, String>>) {
        let _ = respond_to.send(self.child_snapshot());
    }

    pub(super) async fn answer_fork_snapshot(
        &self,
        respond_to: oneshot::Sender<Result<ForkSnapshot, String>>,
    ) {
        let is_mid_turn = self.running.is_some();
        let session_path = self.turn_ctx.chat.path();
        let child_config = match self.child_snapshot() {
            Ok(cfg) => cfg,
            Err(err) => {
                let _ = respond_to.send(Err(err));
                return;
            }
        };
        let cache_lineage = match self.turn_ctx.chat.cache_lineage().await {
            Ok(saved) => saved,
            Err(error) => {
                let _ = respond_to.send(Err(error.to_string()));
                return;
            }
        };
        // A result and its committed baseline publish under the same lock.
        let _publication = self.turn_ctx.bridge.file_read_initialization().lock().await;
        match self.turn_ctx.chat.working_replay_bundle(false).await {
            Ok((bundle, excluded)) => {
                let items = bundle.items.to_vec();
                let file_reads = super::file_read_history::ForkReadHistory::new(
                    &self.turn_ctx,
                    bundle,
                    excluded,
                );
                let mut providers = self.catalog_provider_origins.clone();
                if let Some(active) = self.origins.providers.get(&self.turn_ctx.route_name) {
                    providers
                        .entry(self.turn_ctx.route_name.clone())
                        .or_insert_with(|| active.clone());
                }
                let origins = SubagentOrigins {
                    providers,
                    mcp: self.origins.mcp.clone(),
                };
                let _ = respond_to.send(Ok(ForkSnapshot {
                    cache_lineage,
                    native_cache_policy: !self.turn_ctx.sampler.is_guarded(),
                    items,
                    file_reads,
                    is_mid_turn,
                    session_path,
                    child_config,
                    origins,
                    request_surfaces: Some(Arc::clone(&self.turn_ctx.request_surfaces)),
                }));
            }
            Err(err) => {
                let _ = respond_to.send(Err(err.to_string()));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_drain_agent_inbox(
        &mut self,
        wake_if_idle: bool,
        turn_id: Option<String>,
        origin_message_id: Option<String>,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
        accept: oneshot::Sender<Result<String, String>>,
        nested_busy: bool,
        shutting_down: bool,
    ) {
        if !wake_if_idle {
            if accept.is_closed() {
                return;
            }
            if nested_busy || shutting_down || self.local_teardown_done || self.running.is_some() {
                let _ = accept.send(Ok(String::new()));
                return;
            }
            let drain_tid = turn_id.unwrap_or_default();
            if let Some(drainer) = &self.turn_ctx.inbox_drainer {
                match drainer.drain_ready(false, false, &drain_tid).await {
                    Ok(count) => {
                        let _ = accept.send(Ok(count.to_string()));
                    }
                    Err(err) => {
                        let _ = accept.send(Err(err));
                    }
                }
            } else {
                let _ = accept.send(Err("agent inbox drainer unavailable".into()));
            }
            return;
        }
        if shutting_down
            || self.shutdown_finished
            || self.exit_after_transition
            || self.local_teardown_done
        {
            let _ = accept.send(Err("session shut down".into()));
            return;
        }
        if self.turn_ctx.sampling_blocked {
            let _ = accept.send(Err("model switch failed".into()));
            return;
        }
        if self.cancel_episode.is_some() {
            let _ = accept.send(Err("cancelled".into()));
            return;
        }
        let Some(turn_id) = turn_id else {
            let _ = accept.send(Err("agent wake requires turn_id".into()));
            return;
        };
        let request = TurnRequest::AgentWake {
            turn_id: turn_id.clone(),
            origin_message_id,
            execution_permit,
        };
        let queue_prepared =
            match self.prepare_queue_change(Some((&turn_id, &request, false, false)), false) {
                Ok(prepared) => prepared,
                Err(()) => {
                    let _ = accept.send(Err("content budget exceeded".into()));
                    return;
                }
            };
        let completion = match self.turn_ctx.events.prepare_completion(&turn_id) {
            Ok(prepared) => prepared,
            Err(()) => {
                let _ = accept.send(Err("content budget exceeded".into()));
                return;
            }
        };
        // Atomically claim and acknowledge acceptance before mutating SessionActor state so
        // concurrent `oneshot::Receiver::close()` can never race behind turn creation without
        // blocking `DrainAgentInbox` on any `.await` (sampling_blocked is false and
        // `TurnRequest::AgentWake` spans are always valid, so start/enqueue cannot fail).
        let accepted = match &self.turn_ctx.inbox_drainer {
            Some(drainer) => drainer.accept_agent_turn(&turn_id, accept),
            None => accept.send(Ok(turn_id.clone())).is_ok(),
        };
        if !accepted {
            return;
        }
        self.commit_queue_change(queue_prepared);
        completion.commit();
        let (dummy_tx, _) = oneshot::channel();
        if !nested_busy
            && self.running.is_none()
            && self.holding_release.is_none()
            && self.local_hold.is_none()
            && self.queued.is_empty()
            && self.queue_edit_hold.is_none()
        {
            self.drain_task_events();
            if self.start_turn_input(
                turn_id,
                TurnStart {
                    request,
                    persisted_prompt_index: None,
                },
                dummy_tx,
            ) {
                self.publish_queue_state();
            }
            return;
        }
        let _ = self.enqueue_prompt(turn_id, request, dummy_tx, None);
    }

    #[allow(clippy::too_many_arguments)]
    async fn answer_mark_subagent_taint(
        &self,
        reason: String,
        rollback: bool,
        target_checkpoint: Option<u64>,
        preserve: Option<u64>,
        max_epoch: Option<u64>,
        epoch_out: Option<Arc<std::sync::atomic::AtomicU64>>,
        mut respond_to: oneshot::Sender<Result<u64, String>>,
    ) {
        if !rollback {
            if !self.wait_subagent_taint_hold(&mut respond_to).await {
                return;
            }
            // The manager dropped the receiver before this mark. Do not apply it.
            if respond_to.is_closed() {
                return;
            }
            let result = self
                .turn_ctx
                .rewind
                .mark_open_subagent_with_epoch(&reason)
                .map(|(id, epoch)| {
                    if let Some(out) = epoch_out {
                        out.store(epoch, Ordering::SeqCst);
                    }
                    id
                });
            let _ = respond_to.send(result);
            return;
        }
        self.turn_ctx.rewind.clear_open_subagent_taint_unless_epoch(
            target_checkpoint,
            preserve,
            max_epoch,
        );
        let _ = respond_to.send(Ok(0));
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn wait_subagent_taint_hold(
        &self,
        respond_to: &mut oneshot::Sender<Result<u64, String>>,
    ) -> bool {
        let hold = self
            .test_hooks
            .subagent_taint_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hold) = hold {
            let release = hold.release.notified();
            tokio::pin!(release);
            release.as_mut().enable();
            hold.started.notify_one();
            tokio::select! {
                _ = &mut release => {}
                _ = respond_to.closed() => return false,
            }
        }
        true
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn wait_subagent_taint_hold(
        &self,
        _respond_to: &mut oneshot::Sender<Result<u64, String>>,
    ) -> bool {
        true
    }

    #[cfg(any(test, feature = "test-support"))]
    fn notify_subagent_accept_for_test(&self) {
        let hold = self
            .test_hooks
            .subagent_taint_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hold) = hold {
            hold.started.notify_one();
        }
    }

    fn finish_cancelled_subagent_submit(
        accept: oneshot::Sender<Result<String, String>>,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) {
        let _ = accept.send(Err("cancelled".into()));
        let _ = respond_to.send(TurnOutcome::Cancelled);
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn acquire_accept_send_hold(&self) -> Option<SubagentAcceptSendHold> {
        let hold = self
            .test_hooks
            .accept_send_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hold) = &hold {
            let release = hold.release.notified();
            tokio::pin!(release);
            hold.reached.notify_one();
            release.await;
        }
        hold
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn acquire_accept_send_hold(&self) -> Option<()> {
        None
    }

    #[cfg(any(test, feature = "test-support"))]
    fn notify_accept_send_cancelled(hold: Option<SubagentAcceptSendHold>) {
        if let Some(hold) = &hold {
            hold.sent.notify_one();
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn notify_accept_send_cancelled(_hold: Option<()>) {}

    async fn deliver_subagent_accept(
        &self,
        accept: oneshot::Sender<Result<String, String>>,
        accepted_id: &str,
        managed_start: bool,
        #[cfg(any(test, feature = "test-support"))] hold: Option<SubagentAcceptSendHold>,
        #[cfg(not(any(test, feature = "test-support")))] _hold: Option<()>,
    ) -> bool {
        let sent = match &self.turn_ctx.inbox_drainer {
            Some(drainer) if managed_start => drainer.accept_agent_turn(accepted_id, accept),
            _ => accept.send(Ok(accepted_id.to_owned())).is_ok(),
        };
        #[cfg(any(test, feature = "test-support"))]
        {
            if let Some(hold) = hold {
                hold.sent.notify_one();
                if sent {
                    if let Some(after) = hold.after_sent {
                        let release = after.release.notified();
                        tokio::pin!(release);
                        release.as_mut().enable();
                        after.started.notify_one();
                        release.await;
                    }
                }
            }
            if sent {
                self.notify_subagent_accept_for_test();
            }
        }
        sent
    }

    async fn admit_subagent_prompt(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        route: FollowUpRoute,
        accept: oneshot::Sender<Result<String, String>>,
        respond_to: oneshot::Sender<TurnOutcome>,
        start_if_idle: bool,
    ) {
        self.admit_subagent_prompt_inner(
            prompt_id,
            request,
            route,
            accept,
            respond_to,
            start_if_idle,
            true,
            SubagentTurnOpts::default(),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_subagent_user_prompt(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        skill: Option<HostSubagentSkillMeta>,
        expected_running_turn_id: Option<String>,
        steer_only: bool,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
        accept: oneshot::Sender<Result<String, String>>,
        respond_to: oneshot::Sender<TurnOutcome>,
        allow_start_if_idle: bool,
    ) {
        if self.shutdown_finished || self.exit_after_transition {
            let _ = accept.send(Err("session shut down".into()));
            let _ = respond_to.send(TurnOutcome::Cancelled);
            return;
        }
        if self.cancel_episode.is_some() {
            Self::finish_cancelled_subagent_submit(accept, respond_to);
            return;
        }
        let (route, start_if_idle) = if steer_only {
            let matched_key = self
                .running
                .as_ref()
                .filter(|run| {
                    expected_running_turn_id
                        .as_deref()
                        .is_none_or(|expected| expected == run.prompt_id.as_str())
                        && self.admit_steer_target(&run.key)
                })
                .map(|run| run.key.clone());
            let Some(expected_target) = matched_key else {
                let _ = accept.send(Err("steer target is not active".into()));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "steer target is not active".into(),
                });
                return;
            };
            (FollowUpRoute::StrictSteer { expected_target }, false)
        } else {
            (FollowUpRoute::Queue, allow_start_if_idle)
        };
        let mention_source =
            skill
                .as_ref()
                .map_or(MentionSource::Prompt, |skill| MentionSource::Skill {
                    argument_start: text.len()
                        - super::mentions::skill_arguments(&skill.name, &text).len(),
                });
        self.admit_subagent_prompt_inner(
            prompt_id,
            TurnRequest::Prompt {
                text,
                image_spans,
                mention_source,
            },
            route,
            accept,
            respond_to,
            start_if_idle,
            false,
            SubagentTurnOpts {
                execution_permit,
                skill,
            },
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_subagent_prompt_inner(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        route: FollowUpRoute,
        accept: oneshot::Sender<Result<String, String>>,
        respond_to: oneshot::Sender<TurnOutcome>,
        start_if_idle: bool,
        flush_inbox_first: bool,
        opts: SubagentTurnOpts,
    ) {
        if self.shutdown_finished || self.exit_after_transition {
            let _ = accept.send(Err("session shut down".into()));
            let _ = respond_to.send(TurnOutcome::Cancelled);
            return;
        }
        if self.cancel_episode.is_some() {
            Self::finish_cancelled_subagent_submit(accept, respond_to);
            return;
        }
        if start_if_idle
            && self.turn_ctx.sampling_blocked
            && self.running.is_none()
            && self.holding_release.is_none()
            && self.local_hold.is_none()
            && !self.exclusive_operation_active()
        {
            let _ = accept.send(Err("route is not sampleable".into()));
            let _ = respond_to.send(TurnOutcome::Error {
                message: "model switch failed".into(),
            });
            return;
        }
        let immediate = self
            .waiting_user
            .then(|| self.hub.register_immediate_turn_cancel(None));
        if !turn_request_spans_ok(&request) {
            let _ = accept.send(Err("image attachment state invalid".into()));
            let _ = respond_to.send(TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            });
            return;
        }
        let strict_target = route.strict_target();
        if let Some(expected_target) = strict_target {
            if !self.admit_steer_target(expected_target) {
                let _ = accept.send(Err("steer target is not active".into()));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "steer target is not active".into(),
                });
                return;
            }
        }
        let strict_steer = strict_target.is_some();
        let inject_target = match route {
            FollowUpRoute::Queue | FollowUpRoute::DeferredQueue => None,
            FollowUpRoute::SteerCurrent { expected_target }
            | FollowUpRoute::StrictSteer { expected_target }
            | FollowUpRoute::ClientSteer { expected_target } => self
                .admit_steer_target(&expected_target)
                .then_some(expected_target),
        };
        let accepted_id = if inject_target.is_some() {
            self.running
                .as_ref()
                .map(|run| run.prompt_id.clone())
                .unwrap_or_else(|| prompt_id.clone())
        } else {
            prompt_id.clone()
        };
        let hold = self.acquire_accept_send_hold().await;
        let managed_start = opts.execution_permit.is_some() && !strict_steer;
        if accept.is_closed()
            || (managed_start
                && self
                    .turn_ctx
                    .inbox_drainer
                    .as_ref()
                    .is_some_and(|drainer| drainer.interrupt_requested(&prompt_id)))
        {
            Self::notify_accept_send_cancelled(hold);
            Self::finish_cancelled_subagent_submit(accept, respond_to);
            return;
        }
        let mut queue_prepared =
            match self.prepare_queue_change(Some((&prompt_id, &request, false, false)), false) {
                Ok(prepared) => prepared,
                Err(()) => {
                    let _ = accept.send(Err("content budget exceeded".into()));
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            };
        let completion = {
            match self.turn_ctx.events.prepare_completion(&prompt_id) {
                Ok(prepared) => Some(prepared),
                Err(()) => {
                    let _ = accept.send(Err("content budget exceeded".into()));
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            }
        };
        // Only idle input can be appended without changing queue/steer ordering.
        // New and reloaded children enter through this path before MCP preparation.
        let registered = if !self.sampler_gate_closed() && start_if_idle {
            if flush_inbox_first {
                if let Err(message) = self.flush_idle_agent_inbox().await {
                    let _ = accept.send(Err(message.clone()));
                    let _ = respond_to.send(TurnOutcome::Error { message });
                    return;
                }
            }
            self.flush_pending_task_notices_before_user_turn().await;
            let skill_invocation = opts.skill.as_ref().map(|s| s.display.clone());
            let registration = async {
                let previous_items = self.turn_ctx.chat.items().await?.try_to_mutable()?;
                let previous_ledger = self.turn_ctx.chat.usage_snapshot().await?;
                let index = self.turn_ctx.chat.reserve_prompt_index().await?;
                let TurnRequest::Prompt {
                    text, image_spans, ..
                } = &request
                else {
                    unreachable!()
                };
                let original_input = opts
                    .skill
                    .as_ref()
                    .map(|skill| skill.display.original_input.as_str());
                let user_authored_text = if image_spans.is_empty() {
                    original_input.map(str::to_owned)
                } else {
                    Some(protocol::text_without_image_spans(
                        original_input.unwrap_or(text),
                        image_spans,
                    ))
                };
                self.turn_ctx
                    .chat
                    .push_item(protocol::ConversationItem::User(protocol::UserItem {
                        client_message: None,
                        content: opts
                            .skill
                            .as_ref()
                            .map_or(text, |s| &s.expanded_text)
                            .clone(),
                        images: super::commands::image_refs_in_span_order(image_spans),
                        prompt_index: Some(index),
                        skill_invocation,
                        created_at: None,
                        interjection: false,
                        user_authored_text,
                    }))
                    .await?;
                Ok::<_, chat::ChatError>((index, previous_items, previous_ledger))
            }
            .await;
            match registration {
                Ok(registered) => Some(registered),
                Err(error) => {
                    let message = error.to_string();
                    let _ = accept.send(Err(message.clone()));
                    let _ = respond_to.send(TurnOutcome::Error { message });
                    return;
                }
            }
        } else {
            None
        };
        let will_enqueue = self.sampler_gate_closed() || !start_if_idle;
        let prepared_notice = if will_enqueue && !strict_steer && is_user_queued_request(&request) {
            match self.prepare_queued_notice(&prompt_id, &request, &mut queue_prepared) {
                Ok(notice) => Some(notice),
                Err(()) => {
                    if let Some((index, items, ledger)) = registered {
                        let _ = self
                            .turn_ctx
                            .chat
                            .discard_unaccepted_prompt(index, items, ledger)
                            .await;
                        self.refresh_live_epoch().await;
                    }
                    let _ = accept.send(Err("content budget exceeded".into()));
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            }
        } else {
            None
        };
        if !self
            .deliver_subagent_accept(accept, &accepted_id, managed_start, hold)
            .await
        {
            if let Some(notice) = prepared_notice {
                notice.rollback(self.queue_funding.as_mut());
            }
            let outcome = if let Some((index, items, ledger)) = registered {
                match self
                    .turn_ctx
                    .chat
                    .discard_unaccepted_prompt(index, items, ledger)
                    .await
                {
                    Ok(()) => {
                        self.refresh_live_epoch().await;
                        TurnOutcome::Cancelled
                    }
                    Err(error) => TurnOutcome::Error {
                        message: error.to_string(),
                    },
                }
            } else {
                TurnOutcome::Cancelled
            };
            let _ = respond_to.send(outcome);
            return;
        }
        self.commit_queue_change(queue_prepared);
        if let Some(completion) = completion {
            completion.commit();
        }
        *self
            .hub
            .last_accepted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(accepted_id);
        if will_enqueue {
            let _ = self.enqueue_prompt_with_opts_and_notice(
                prompt_id,
                request,
                respond_to,
                inject_target,
                strict_steer,
                opts,
                prepared_notice,
            );
            return;
        }
        if let Some(notice) = prepared_notice {
            notice.rollback(self.queue_funding.as_mut());
        }
        let persisted_prompt_index = registered.map(|(index, _, _)| index);
        let start = TurnStart {
            request,
            persisted_prompt_index,
        };
        let started = if self.waiting_user {
            self.start_waiting_answer_with_opts(
                prompt_id, start, respond_to, false, immediate, opts,
            )
            .await
        } else {
            self.start_turn_input_with_wake_opts(prompt_id, start, respond_to, None, opts)
        };
        if started {
            self.publish_queue_state();
        }
    }

    fn child_snapshot(&self) -> Result<ChildSessionConfig, String> {
        if self.turn_ctx.sampling_blocked {
            return Err("route is not sampleable".into());
        }
        let thinking = self.stored_thinking();
        let route = self.effective_route();
        let routes = if self.turn_ctx.routes.is_empty() {
            vec![route.clone()]
        } else {
            self.turn_ctx.routes.clone()
        };
        let prompt_profile = self.profile.clone();
        let policy = self.turn_ctx.effective_policy();
        let skills = self.turn_ctx.extensions.skills_config();
        let discovery_roots = self.turn_ctx.extensions.discovery_roots();
        let max_turns = match &self.reload_seed {
            Some(seed) => self.turn_ctx.max_turns.unwrap_or(seed.max_turns),
            None => 100,
        };
        let auto_compact_threshold_percent = self.turn_ctx.sampler.auto_compact_threshold_percent();
        let mut reload_spec = match &self.reload_seed {
            Some(seed) => seed.clone(),
            None => self.ephemeral_reload_spec(&route),
        };
        let role = reload_spec.to_role();
        let effective_tool_scope = reload_spec.effective_tool_scope.clone();
        let can_background_bash = reload_spec.can_background_bash;
        reload_spec.version = crate::AGENT_RECORD_VERSION;
        reload_spec.cwd = self.turn_ctx.cwd.clone();
        reload_spec
            .definition
            .sync_from_prompt_profile(&prompt_profile);
        reload_spec.policy = PersistedSessionPolicy::from_policy(&policy);
        reload_spec.skills = skills.clone();
        reload_spec.discovery_roots = discovery_roots.clone();
        reload_spec.auto_compact_threshold_percent = auto_compact_threshold_percent;
        reload_spec.max_turns = max_turns;
        reload_spec.tools_config = self.turn_ctx.bridge.snapshot().tools_config().clone();
        reload_spec.route = PersistedRouteSettings::from_route(&route, thinking);
        Ok(ChildSessionConfig {
            cwd: self.turn_ctx.cwd.clone(),
            prompt_profile,
            route,
            routes,
            thinking_level: thinking,
            policy,
            mcp_servers: self.mcp_servers.clone(),
            skills,
            discovery_roots,
            auto_compact_threshold_percent,
            max_turns,
            role,
            effective_tool_scope,
            can_background_bash,
            initial_items: None,
            fork_surface: self.turn_ctx.inherited_fork_surface.as_deref().cloned(),
            reload_spec,
        })
    }

    fn ephemeral_reload_spec(&self, route: &RouteSnapshot) -> PersistedChildConfig {
        let revision = definition_fingerprint("");
        let mut mcp = BTreeMap::new();
        for name in self.mcp_servers.keys() {
            mcp.insert(
                name.clone(),
                ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: name.clone(),
                    revision: revision.clone(),
                },
            );
        }
        let credential_refs = if route.endpoint.auth_scheme == AuthScheme::None {
            Vec::new()
        } else {
            vec![CredentialRef::Unavailable]
        };
        let role = default_child_role();
        let effective_policy = self.turn_ctx.effective_policy();
        let effective_tool_scope = self.turn_ctx.bridge.tool_scope();
        let can_background_bash = self.turn_ctx.bridge.can_background_bash();
        let mut spec = PersistedChildConfig {
            version: crate::AGENT_RECORD_VERSION,
            cwd: self.turn_ctx.cwd.clone(),
            definition: PersistedAgentDefinition::from_prompt_profile(&self.profile),
            policy: PersistedSessionPolicy::from_policy(&effective_policy),
            skills: self.turn_ctx.extensions.skills_config(),
            discovery_roots: self.turn_ctx.extensions.discovery_roots(),
            auto_compact_threshold_percent: self.turn_ctx.sampler.auto_compact_threshold_percent(),
            max_turns: self
                .turn_ctx
                .max_turns
                .unwrap_or(super::background_finish::DEFAULT_CHILD_MAX_TURNS),
            route: PersistedRouteSettings::from_route(route, self.stored_thinking()),
            provider: ConfigRef {
                source: ConfigSourceRef::Ephemeral,
                selector: route.model_id.clone(),
                revision,
            },
            mcp,
            credential_refs,
            role_name: role.name.clone(),
            role_instructions: role.instructions,
            effective_tool_scope: effective_tool_scope.clone(),
            tools_config: self.turn_ctx.bridge.snapshot().tools_config().clone(),
            can_delegate: role.can_delegate && effective_tool_scope.allows("spawn_agent"),
            can_background_bash,
            fork_turns: tools::ForkTurns::None,
            output: role.output.clone(),
            fork_surface_path: None,
            wait_bounds: self.root_wait_bounds,
            max_resident_subagents: self.root_max_resident_subagents,
        };
        self.overlay_origins(&mut spec, route);
        spec
    }

    fn overlay_origins(&self, spec: &mut PersistedChildConfig, route: &RouteSnapshot) {
        if let Some(origin) = self.origins.providers.get(&route.route_name) {
            spec.provider = origin.config_ref.clone();
            spec.credential_refs = origin.credential_refs.clone();
        }
        for (name, mcp_ref) in &self.origins.mcp {
            if self.mcp_servers.contains_key(name) {
                spec.mcp.insert(name.clone(), mcp_ref.clone());
            }
        }
    }

    fn effective_route(&self) -> RouteSnapshot {
        super::route_bind::current_route_snapshot(&self.turn_ctx)
    }

    fn publish_live_config(&self) {
        if self.turn_ctx.sampling_blocked {
            return;
        }
        if let Some(slot) = &self.live_config {
            *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some(RouteConfigSnapshot {
                    route: self.effective_route(),
                    origins: self.origins.clone(),
                });
        }
    }

    fn bind_provider_origin(&mut self, origin: Option<ProviderOrigin>) {
        let route_name = self.turn_ctx.route_name.clone();
        match origin {
            Some(origin) => {
                self.origins.providers.insert(route_name, origin);
            }
            None => {
                self.origins.providers.remove(&route_name);
            }
        }
        self.publish_live_config();
    }

    pub(super) fn bind_catalog_provider_origin(&mut self) {
        self.bind_provider_origin(
            self.catalog_provider_origins
                .get(&self.turn_ctx.route_name)
                .cloned(),
        );
    }

    async fn replace_route_catalog(
        &mut self,
        mut routes: Vec<RouteSnapshot>,
        default_thinking_level: protocol::ThinkingLevel,
        origins: Option<RouteCatalogOrigins>,
    ) -> Result<(), String> {
        for route in &mut routes {
            route
                .endpoint
                .command_cwd
                .get_or_insert_with(|| self.turn_ctx.cwd.clone());
        }
        if let Some(global) = origins.as_ref().and_then(|o| o.prompt_cache_enabled) {
            self.turn_ctx
                .sampler
                .apply_prompt_cache_switch(global)
                .await?;
            self.turn_ctx.aux_model.root_cache_switch.publish(global);
            if let Some(startup) = &mut self.turn_ctx.startup_route {
                startup.endpoint.apply_prompt_cache_switch(global);
            }
            if let Some(slot) = &self.turn_ctx.live_route {
                slot.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .endpoint
                    .apply_prompt_cache_switch(global);
            }
        }
        let previous_count = self.turn_ctx.routes.len();
        self.turn_ctx.routes = routes;
        self.turn_ctx.default_thinking_level = default_thinking_level;
        self.turn_ctx
            .aux_model
            .sync_catalog_routes(&self.turn_ctx.routes);
        if let Some(origins) = origins {
            self.catalog_provider_origins = origins.providers;
            self.startup_provider_origin = origins.startup;
            self.live_config = Some(origins.live);
            match origins.bind_active {
                Some(RouteOriginBinding::Catalog) => self.bind_catalog_provider_origin(),
                Some(RouteOriginBinding::Startup) => {
                    self.bind_provider_origin(self.startup_provider_origin.clone())
                }
                None => {}
            }
        }
        // Opening a refreshed picker does not apply its endpoint. Keep the
        // published active source paired with the sampler until a successful bind.
        self.publish_live_config();
        tracing::debug!(target: "tandrio::catalog", kind = "model_catalog_refreshed",
            session_id = self.turn_ctx.executor_session_id.as_str(),
            history_epoch = self.turn_ctx.events.history_epoch(),
            previous_count, count = self.turn_ctx.routes.len());
        Ok(())
    }

    fn apply_set_small_model(
        &mut self,
        small_model: crate::aux_model::SmallModelRoute,
    ) -> Result<(), String> {
        let next = match small_model {
            crate::aux_model::SmallModelRoute::Available(mut route) => {
                route
                    .endpoint
                    .command_cwd
                    .get_or_insert_with(|| self.turn_ctx.cwd.clone());
                let resolved = self
                    .turn_ctx
                    .routes
                    .iter()
                    .find(|existing| {
                        existing.route_name == route.route_name
                            && existing.model_id == route.model_id
                    })
                    .cloned()
                    .unwrap_or(route);
                crate::aux_model::SmallModelRoute::Available(resolved)
            }
            other => other,
        };
        self.turn_ctx.aux_model.set_small_model(next);
        let has_grades =
            crate::subagents::model::SpawnModels::for_session(&self.turn_ctx).has_grades();
        self.turn_ctx.bridge.refresh_spawn_grades(has_grades);
        Ok(())
    }

    fn discard_unprocessed(&mut self) {
        while let Some(pending) = self.config_queue.pop_front() {
            let _ = pending.reply.send(Err("session shut down".into()));
        }

        while let Ok(cmd) = self.mailbox.try_recv() {
            self.nack_unprocessed(cmd);
        }
        while let Some(cmd) = self.deferred.pop_front() {
            self.nack_unprocessed(cmd);
        }
    }

    fn nack_unprocessed(&mut self, cmd: SessionCommand) {
        match cmd {
            SessionCommand::SubmitConfig { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ReadConfig { respond_to } => {
                let _ = respond_to.send(self.committed_config());
            }
            // A closed actor cannot vouch for the previously active route.
            SessionCommand::SamplingBlocked { .. } => {}
            SessionCommand::StartLocalQuery { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ContextSnapshot { respond_to } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }

            SessionCommand::SubmitSubagentPrompt {
                accept, respond_to, ..
            }
            | SessionCommand::SubmitSubagentUserPrompt {
                accept, respond_to, ..
            } => {
                let _ = accept.send(Err("session shut down".into()));
                let _ = respond_to.send(TurnOutcome::Cancelled);
            }
            SessionCommand::Prompt {
                respond_to,
                accepted_to,
                client_submission,
                ..
            } => {
                let rejection = client_submission.map_or(
                    chat::PromptInsertError::NotInserted,
                    ClientSubmission::reject,
                );
                if let Some(accepted_to) = accepted_to {
                    let _ = accepted_to.send(Err(rejection));
                }
                let _ = respond_to.send(TurnOutcome::Cancelled);
            }
            SessionCommand::SkillPrompt { respond_to, .. } => {
                let _ = respond_to.send(TurnOutcome::Cancelled);
            }
            SessionCommand::ForkBarrier { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::SnapshotForSubagent { respond_to } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::PersistAcceptedBackgroundWakeTaint { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ConfirmShutdown { respond_to } => {
                self.shutdown_replies.push(respond_to);
            }
            SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                self.shutdown_with_report_replies.push(respond_to);
            }
            SessionCommand::GetItems { respond_to } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::Delete { respond_to } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::Compact { respond_to, .. } => {
                self.trace_compaction_skipped("shutdown");
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::Rewind { respond_to, .. } => {
                let _ = respond_to.send(RewindReport::error("session shut down"));
            }
            SessionCommand::SetRoute { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::SetModel { respond_to, .. }
            | SessionCommand::SetEffort { respond_to, .. }
            | SessionCommand::SetEffortAuto { respond_to, .. }
            | SessionCommand::SetSkillEnabled { respond_to, .. }
            | SessionCommand::Reconnect { respond_to, .. }
            | SessionCommand::Reload { respond_to, .. }
            | SessionCommand::SkillsReload { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ReloadResources { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ReloadResourcesCompleted { .. }
            | SessionCommand::SkillsDirtyRefreshCompleted { .. } => {}
            SessionCommand::ReplaceRoutes { respond_to, .. }
            | SessionCommand::SetSmallModel { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ReadAutoCompactThreshold { respond_to } => {
                let _ = respond_to.send(self.turn_ctx.sampler.auto_compact_threshold_percent());
            }
            #[cfg(test)]
            SessionCommand::ScanAgentsAndRolesCandidateForTest { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::QueueTake { respond_to, .. } => {
                let _ = respond_to.send(None);
            }
            SessionCommand::Cancel { respond_to, .. }
            | SessionCommand::CancelForShutdown { respond_to }
            | SessionCommand::InterruptAgent { respond_to, .. } => {
                let _ = respond_to.send(Vec::new());
            }
            SessionCommand::CancelTurn { respond_to, .. } => {
                let _ =
                    respond_to.send(tools::HostCancelOutcome::Failed("session shut down".into()));
            }
            SessionCommand::CheckBackgroundTurn { respond_to, .. } => {
                let _ = respond_to.send(BackgroundAnswer::Interrupted);
            }
            SessionCommand::ClaimBackgroundInput { respond_to, .. } => {
                let _ = respond_to.send(InputClaim::Interrupted);
            }
            SessionCommand::CommitBackgroundTurn { respond_to, .. } => {
                let _ = respond_to.send(CommitAnswer::Interrupted);
            }
            SessionCommand::LeasePendingSteers { respond_to, .. } => {
                let _ = respond_to.send(None);
            }
            SessionCommand::ListTasks { respond_to } => {
                let _ = respond_to.send(Ok(Vec::new()));
            }
            SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::KillSessionTask { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::DrainAgentInbox { accept, .. } => {
                let _ = accept.send(Err("session shut down".into()));
            }
            SessionCommand::SnapshotForFork { respond_to } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::InsertLocal {
                client_submission,
                accepted_to,
                ..
            } => {
                let rejection = client_submission.map_or(
                    chat::PromptInsertError::NotInserted,
                    ClientSubmission::reject,
                );
                let _ = accepted_to.send(Err(rejection));
            }
            SessionCommand::FinishLocal { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ReleaseLocal { .. } => {}
            SessionCommand::SkillClient {
                client_submission,
                accepted_to,
                respond_to,
                ..
            } => {
                let rejection = client_submission.reject();
                let _ = accepted_to.send(Err(rejection));
                let _ = respond_to.send(TurnOutcome::Cancelled);
            }
            _ => {}
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn take_shutdown_test_failure(&mut self) -> Option<String> {
        let hold_epoch = self.test_hooks.shutdown_hold_epoch.load(Ordering::SeqCst);
        let hold = self
            .test_hooks
            .shutdown_test_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match (&self.test_hooks.fired_hold_epoch, hold) {
            (Some((prev_epoch, prev_err)), _) if *prev_epoch == hold_epoch => prev_err.clone(),
            (_, Some(hold)) => {
                let release = hold.release.notified();
                tokio::pin!(release);
                release.as_mut().enable();
                hold.started.notify_one();
                release.await;
                let err = hold.fail_with;
                self.test_hooks.fired_hold_epoch = Some((hold_epoch, err.clone()));
                err
            }
            (_, None) => {
                self.test_hooks.fired_hold_epoch = Some((hold_epoch, None));
                None
            }
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn take_shutdown_test_failure(&mut self) -> Option<String> {
        None
    }

    pub(super) async fn shutdown_session(&mut self) -> bool {
        if self.shutdown_finished {
            return true;
        }
        self.turn_ctx.bridge.tasks.close_admissions();
        let mut failure = self.take_shutdown_test_failure().await;
        if !self.local_teardown_done {
            self.fail_queue(TurnOutcome::Cancelled);
            self.publish_queue_state();
            self.cancel_skills_reload();
            if let Some(op) = self.skills_reload.take() {
                let _ = op.respond_to.send(Err("cancelled".into()));
            }
            self.cancel_resources_reload(false);
            if let Some(op) = self.resources_reload.take() {
                let _ = op.respond_to.send(Err("session shut down".into()));
                for fork_tx in op.deferred_fork_snapshots {
                    let _ = fork_tx.send(Err("session shut down".into()));
                }
            }
            if let Err(error) = self.shutdown_extension_op().await {
                if failure.is_none() {
                    failure = Some(error);
                }
            }
            self.shutdown_running().await;
            self.publish_queue_state();
        }
        let shutdown_report = self
            .turn_ctx
            .bridge
            .tasks
            .shutdown_all_bounded(tools::SHUTDOWN_BUDGET)
            .await;
        let is_delete = self.delete_reply.is_some();
        if !is_delete && !self.local_teardown_done {
            self.drain_task_events();
        }
        if !self.local_teardown_done {
            self.discard_unprocessed();
            self.local_teardown_done = true;
        }

        if let Some(store) = self.turn_ctx.bridge.tasks.log_store() {
            if let Err(error) = store.sync_meta().await {
                if failure.is_none() {
                    failure = Some(format!("failed to persist task metadata: {error}"));
                }
            }
            if failure.is_none()
                && shutdown_report.cleanup_unconfirmed_task_ids.is_empty()
                && !shutdown_report.timed_out
            {
                store.quiesce_for_delete().await;
            }
        }

        let clean = failure.is_none()
            && shutdown_report.cleanup_unconfirmed_task_ids.is_empty()
            && !shutdown_report.timed_out;

        if let Some(reply) = self.delete_reply.take() {
            let delete_result = if let Some(msg) = &failure {
                Err(msg.clone())
            } else if !shutdown_report.cleanup_unconfirmed_task_ids.is_empty() {
                Err(format!(
                    "session delete failed: unconfirmed background tasks: [{}]",
                    shutdown_report.cleanup_unconfirmed_task_ids.join(", ")
                ))
            } else if shutdown_report.timed_out {
                Err("session delete failed: background task cleanup timed out".into())
            } else {
                if let Some(ledger) = &self.turn_ctx.changes {
                    let session_path = self.turn_ctx.chat.persistent_path();
                    if session_path
                        .as_deref()
                        .is_some_and(|path| ledger.stores_session(path))
                    {
                        ledger.quiesce_for_delete().await;
                    }
                }
                let hook = self
                    .hub
                    .before_delete
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                if let Some(hook) = hook {
                    match self.drive_delete_hook(hook).await {
                        Ok(()) => self
                            .turn_ctx
                            .chat
                            .delete()
                            .await
                            .map_err(|err| err.to_string()),
                        Err(error) => Err(error),
                    }
                } else {
                    self.turn_ctx
                        .chat
                        .delete()
                        .await
                        .map_err(|err| err.to_string())
                }
            };
            let _ = reply.send(delete_result);
        }
        if let Some(ledger) = &self.turn_ctx.changes {
            ledger.wait_saves().await;
        }
        // Retire the actor's final snapshot without invalidating any reader of
        // an earlier paid preview. Closed handles share the empty sentinel.
        *self
            .hub
            .queue_preview
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = super::QueuePreviews::empty_shared();
        let result: Result<tools::ShutdownCleanupReport, String> = match failure {
            Some(message) => Err(message),
            None => Ok(shutdown_report),
        };
        if clean {
            self.shutdown_finished = true;
            self.hub.root_shutdown_clean.store(true, Ordering::Release);
            self.mailbox.close();
        } else {
            self.exit_after_transition = false;
        }
        self.shutdown_report = Some(result.clone());
        for reply in self.shutdown_replies.drain(..) {
            let _ = reply.send(result.as_ref().map(|_| ()).map_err(|e| e.clone()));
        }
        for reply in self.shutdown_with_report_replies.drain(..) {
            let _ = reply.send(result.clone());
        }
        clean
    }

    /// Child shutdown publishes its terminal notice back to this actor.
    /// Waiting for that shutdown without reading the mailbox deadlocks delete.
    async fn drive_delete_hook(&mut self, hook: SessionStopHook) -> Result<(), String> {
        let work = hook();
        tokio::pin!(work);
        let mut mailbox_open = true;
        loop {
            tokio::select! {
                biased;
                result = &mut work => return result,
                cmd = self.mailbox.recv(), if mailbox_open => {
                    match cmd {
                        Some(SessionCommand::DrainAgentInbox {
                            wake_if_idle: false,
                            accept,
                            ..
                        }) => {
                            let _ = accept.send(Ok(String::new()));
                        }
                        Some(other) => self.nack_unprocessed(other),
                        None => mailbox_open = false,
                    }
                }
            }
        }
    }

    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.turn_ctx.extensions.set_epoch(self.epoch);
    }

    fn prime_initialize(&mut self) {
        if !self.turn_ctx.extensions.has_enabled_mcp_servers() {
            return;
        }
        self.start_extension_op(ExtensionOperationKind::Initialize, None, None, None);
    }

    fn publish_mcp_status(&self, operation_id: &str, generation: u64) {
        let _ = self.turn_ctx.events.send(SessionEvent::McpServersUpdated {
            epoch: self.epoch,
            operation_id: operation_id.to_string(),
            generation,
            servers: self.turn_ctx.extensions.mcp_status(),
        });
    }

    fn start_extension_op(
        &mut self,
        kind: ExtensionOperationKind,
        operation_id: Option<String>,
        respond_to: Option<oneshot::Sender<Result<(), String>>>,
        server: Option<String>,
    ) {
        let operation_id = operation_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let epoch = self.epoch;
        let generation = self.turn_ctx.extensions.generation();
        let cancel = CancellationToken::new();
        let connecting = matches!(
            kind,
            ExtensionOperationKind::Initialize | ExtensionOperationKind::Reconnect
        );
        self.turn_ctx.extensions.begin_operation(
            &operation_id,
            kind,
            connecting,
            server.as_deref(),
        );
        let _ = self
            .turn_ctx
            .events
            .send(SessionEvent::ExtensionOperationUpdated {
                operation_id: operation_id.clone(),
                epoch,
                generation,
                kind,
                in_flight: true,
                error: None,
            });
        self.publish_mcp_status(&operation_id, generation);
        let ops = self.turn_ctx.extensions.clone();
        let cmd_tx = self.cmd_tx.clone();
        let worker_cancel = cancel.clone();
        let worker_id = operation_id.clone();
        let worker_server = server;
        let join = tokio::spawn(async move {
            let result = match kind {
                ExtensionOperationKind::Initialize => ops.run_initialize(&worker_cancel).await,
                ExtensionOperationKind::Reconnect | ExtensionOperationKind::Reload => {
                    ops.run_reconnect_or_reload(kind, &worker_cancel, worker_server.as_deref())
                        .await
                }
            };
            let status = ops.status_from_runtime().unwrap_or(match (kind, &result) {
                (_, Ok(())) => ExtensionServerStatus::Ready,
                (ExtensionOperationKind::Initialize, Err(_)) => ExtensionServerStatus::Stopped,
                (_, Err(_)) => ExtensionServerStatus::Stopped,
            });
            let next_generation = ops.generation();
            let next_generation = if result.is_ok() && next_generation == generation {
                generation.saturating_add(1)
            } else {
                next_generation
            };
            let _ = cmd_tx.send(SessionCommand::ExtensionCompleted {
                operation_id: worker_id,
                epoch,
                generation,
                kind,
                result,
                status,
                next_generation,
            });
        });
        self.extension_op = Some(InFlightExtension {
            operation_id,
            epoch,
            generation,
            kind,
            cancel,
            join,
            respond_to,
        });
    }

    fn cancel_extension_op(&mut self) {
        let Some(op) = self.extension_op.as_ref() else {
            return;
        };
        op.cancel.cancel();
    }

    async fn shutdown_extension_op(&mut self) -> Result<(), String> {
        self.bump_epoch();
        let Some(op) = self.extension_op.take() else {
            return self.turn_ctx.extensions.shutdown_runtime().await;
        };
        op.cancel.cancel();
        let result = self.turn_ctx.extensions.shutdown_runtime().await;
        op.join.abort();
        let _ = op.join.await;
        if let Some(tx) = op.respond_to {
            let _ = tx.send(Err("cancelled".into()));
        }
        let _ = self
            .turn_ctx
            .events
            .send(SessionEvent::ExtensionOperationUpdated {
                operation_id: op.operation_id,
                epoch: op.epoch,
                generation: op.generation,
                kind: op.kind,
                in_flight: false,
                error: Some("cancelled".into()),
            });
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_extension_completed(
        &mut self,
        operation_id: String,
        epoch: u64,
        generation: u64,
        kind: ExtensionOperationKind,
        result: Result<(), String>,
        status: ExtensionServerStatus,
        next_generation: u64,
    ) {
        let matches = self.extension_op.as_ref().is_some_and(|op| {
            op.operation_id == operation_id
                && op.epoch == epoch
                && op.kind == kind
                && op.generation == generation
        });
        if !matches {
            return;
        }
        let op = self.extension_op.take().expect("matched in-flight op");
        let before_mcp_generation = self.turn_ctx.bridge.snapshot().generation;
        let trigger = match kind {
            ExtensionOperationKind::Initialize => "initialize",
            ExtensionOperationKind::Reconnect => "reconnect",
            ExtensionOperationKind::Reload => "reload",
        };
        self.turn_ctx.extensions.apply_mcp_tools_for(
            &self.turn_ctx.bridge,
            Some(&self.turn_ctx.executor_session_id),
            trigger,
        );
        if self.turn_ctx.bridge.snapshot().generation != before_mcp_generation {
            self.turn_ctx.context_state.invalidate();
        }
        self.turn_ctx
            .extensions
            .commit_completion(status, next_generation);
        if result.is_err() && !op.cancel.is_cancelled() {
            tracing::warn!(target: "tandrio::catalog", kind = "mcp_refresh_failed",
                session_id = self.turn_ctx.executor_session_id.as_str(),
                history_epoch = self.turn_ctx.events.history_epoch(), trigger,
                previous_generation = before_mcp_generation, generation = next_generation);
        }
        let result = result.map_err(|error| mcp::redact_status_error(&error));
        let error = result.as_ref().err().cloned();
        if let Some(tx) = op.respond_to {
            let _ = tx.send(result);
        }
        let _ = self
            .turn_ctx
            .events
            .send(SessionEvent::ExtensionOperationUpdated {
                operation_id: operation_id.clone(),
                epoch,
                generation: next_generation,
                kind,
                in_flight: false,
                error,
            });
        self.publish_mcp_status(&operation_id, next_generation);
    }

    fn apply_set_model(
        &mut self,
        _model: String,
        _context_window: Option<u64>,
        _max_completion_tokens: Option<u32>,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if self.route_switch_busy() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        let _ = respond_to.send(Err("unknown model".into()));
    }

    pub(super) fn committed_config(&self) -> super::CommittedConfig {
        let endpoint =
            super::in_effect_endpoint(&self.turn_ctx.sampler, self.turn_ctx.accepts_images);
        self.committed_config_with_endpoint(
            endpoint,
            self.unavailable_providers(),
            self.turn_ctx.routes.clone(),
            self.turn_ctx.sampler.active_windows(),
        )
    }

    async fn context_snapshot(&self) -> Result<super::ContextReport, String> {
        let scope = self.turn_ctx.provider_scope.clone();
        let images = self.turn_ctx.accepts_images;
        let route_name = self.turn_ctx.route_name.clone();
        let revision = self.turn_ctx.context_state.revision();
        let anchor_epoch = self.turn_ctx.context_state.anchor_epoch();
        let endpoint = self.turn_ctx.sampler.current_endpoint();
        let projection = super::context::Projection {
            scope: scope.clone(),
            images,
            revision,
        };
        let windows = self.turn_ctx.sampler.active_windows();
        let snapshot_identity = super::context::SnapshotIdentity {
            windows,
            auth_generation: self.turn_ctx.sampler.active_auth_generation(),
        };
        let threshold = self.turn_ctx.sampler.auto_compact_threshold_percent();
        let cache_enabled = super::in_effect_endpoint(&self.turn_ctx.sampler, images)
            .prompt_cache
            .enabled;
        let extension_snapshot = self
            .turn_ctx
            .extensions
            .turn_snapshot(&self.turn_ctx.bridge);
        let spawn_models = crate::subagents::model::SpawnModels::for_session(&self.turn_ctx);
        let request_tools = super::context::request_tools(
            self.turn_ctx
                .inherited_fork_surface
                .as_ref()
                .map(|surface| surface.tool_specs.as_slice()),
            &extension_snapshot.tools,
            self.turn_ctx.bridge.agent_control().is_some(),
            spawn_models.has_grades(),
        );
        let extension = if self.turn_ctx.inherited_fork_surface.is_some() {
            String::new()
        } else {
            extension_snapshot.extension_context.clone()
        };
        let extension_spans = if self.turn_ctx.inherited_fork_surface.is_some() {
            Vec::new()
        } else {
            extension_snapshot.spans.clone()
        };

        #[cfg(any(test, feature = "test-support"))]
        let snapshot_result = {
            let hold = self
                .turn_ctx
                .test_hooks
                .context_snapshot_read_hold
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            read_model_context_usage_snapshot(&self.turn_ctx.chat, hold).await
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let snapshot_result = self.turn_ctx.chat.model_context_usage_snapshot().await;
        let (items, ledger) = snapshot_result.map_err(|error| error.to_string())?;

        let current_identity = super::context::SnapshotIdentity {
            windows: self.turn_ctx.sampler.active_windows(),
            auth_generation: self.turn_ctx.sampler.active_auth_generation(),
        };
        if !super::context::snapshot_identity_stable(snapshot_identity, current_identity)
            || self.turn_ctx.context_state.revision() != revision
            || self.turn_ctx.context_state.anchor_epoch() != anchor_epoch
            || self.turn_ctx.provider_scope != scope
            || self.turn_ctx.accepts_images != images
            || self.turn_ctx.route_name != route_name
            || endpoint != self.turn_ctx.sampler.current_endpoint()
        {
            return Err("context changed while reading snapshot".into());
        }

        let request = super::context::project(
            &self.turn_ctx,
            &items,
            scope,
            images,
            request_tools,
            &extension,
        )
        .map_err(|error| error.to_string())?;
        let system_spans = request
            .items
            .iter()
            .find_map(|item| match item {
                protocol::ConversationItem::System(system) => {
                    Some(self.turn_ctx.context_state.request_system_spans(
                        &system.content,
                        &extension,
                        &extension_spans,
                    ))
                }
                _ => None,
            })
            .unwrap_or_default();
        let (estimate, breakdown) =
            super::context::breakdown::collect(&request, &system_spans, &extension_snapshot.tools);
        let valid = self.turn_ctx.context_state.matches(&projection);
        let occupancy = super::context::occupancy(&ledger, valid, images, estimate);
        let estimate_tokens = estimate.input_tokens();
        let conservative_tokens = estimate.conservative_input_tokens();
        let has_estimate = estimate_tokens > 0 || conservative_tokens > 0;
        let cache = super::CacheUsageSnapshot::for_projection(&ledger, valid);
        let used =
            (has_estimate || occupancy.provider || cache.reported_zero).then_some(occupancy.used);
        let known_zero = occupancy.provider || cache.reported_zero;
        let window = windows.known();
        let space = window
            .zip(used)
            .map(|(window, used)| super::space(window, threshold, used, occupancy.decision));

        let final_identity = super::context::SnapshotIdentity {
            windows: self.turn_ctx.sampler.active_windows(),
            auth_generation: self.turn_ctx.sampler.active_auth_generation(),
        };
        if !super::context::snapshot_identity_stable(snapshot_identity, final_identity)
            || self.turn_ctx.context_state.revision() != revision
            || self.turn_ctx.context_state.anchor_epoch() != anchor_epoch
            || self.turn_ctx.provider_scope != projection.scope
            || self.turn_ctx.accepts_images != images
            || self.turn_ctx.route_name != route_name
            || endpoint != self.turn_ctx.sampler.current_endpoint()
        {
            return Err("context changed while reading snapshot".into());
        }

        Ok(super::ContextReport {
            model: self.turn_ctx.provider_scope.model.clone(),
            window,
            used,
            estimate: has_estimate
                .then_some(estimate_tokens)
                .or_else(|| known_zero.then_some(0)),
            conservative: has_estimate
                .then_some(conservative_tokens)
                .or_else(|| known_zero.then_some(0)),
            provider: occupancy.provider,
            threshold,
            space,
            breakdown,
            cache_enabled,
            cache,
            cache_counts_incomplete: ledger.cache_counts_incomplete,
        })
    }

    fn committed_config_with_endpoint(
        &self,
        endpoint: sampler::EndpointUpdate,
        disabled: std::collections::BTreeSet<String>,
        routes: Vec<super::RouteSnapshot>,
        windows: sampler::ModelWindows,
    ) -> super::CommittedConfig {
        let mode = if self.turn_ctx.permission.bypass() {
            super::PermissionMode::Bypass
        } else if self.turn_ctx.permission.auto_approve() {
            super::PermissionMode::Auto
        } else if self.turn_ctx.permission.accept_edits() {
            super::PermissionMode::AcceptEdits
        } else {
            super::PermissionMode::Default
        };
        super::CommittedConfig {
            revision: self.config_revision,
            active_turn: self
                .committing_prompt
                .clone()
                .or_else(|| self.running.as_ref().map(|run| run.prompt_id.clone())),
            route: super::RouteSnapshot {
                route_name: self.turn_ctx.route_name.clone(),
                model_id: self.turn_ctx.provider_scope.model.clone(),
                endpoint,
                reasoning: self.turn_ctx.reasoning,
                startup_thinking: self.stored_thinking(),
                thinking_map: self.turn_ctx.thinking_map.clone(),
                parallel_tool_calls: self.turn_ctx.sampler.parallel_tool_calls(),
            },
            routes,
            effort: self.stored_thinking(),
            effort_auto: self.turn_ctx.effort_auto.load(Ordering::Acquire),
            mode,
            context_window: windows.context_window,
            context_window_known: windows.context_window_known,
            max_output: windows.max_completion_tokens,
            compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
            unavailable_providers: disabled,
        }
    }

    /// Prepay an allocation superset, not a prediction of the route decision.
    /// Current plus candidate rows cover any successful actor commit. The
    /// placeholder is dropped before the authoritative committed state is read.
    fn prepare_config_notification(
        &self,
        change: &super::SessionConfigChange,
    ) -> Result<super::events::PreparedSessionEvent, String> {
        let provider = self
            .hub
            .disabled_providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let budget = self.turn_ctx.events.budget();
        let limit = budget
            .as_ref()
            .map(|budget| budget.snapshot().max_bytes)
            .unwrap_or(usize::MAX);
        let mut result = Err("configuration snapshot unavailable".to_owned());
        // ACP may hold its catalog read lock throughout the callback. Window
        // synchronization takes the auth lock, which logout holds before
        // writing the catalog, so it must finish before that callback starts.
        let windows = self.turn_ctx.sampler.active_windows();
        provider(&mut |disabled| {
            result = self.turn_ctx.sampler.with_current_endpoint(|endpoint| {
                let selected = if let super::SessionConfigChange::Route { provider, model } = change
                {
                    Some(
                        self.turn_ctx
                            .routes
                            .iter()
                            .find(|route| route.route_name == *provider && route.model_id == *model)
                            .ok_or("unknown model")?,
                    )
                } else {
                    None
                };
                let added = if let super::SessionConfigChange::Catalog { routes } = change {
                    routes.as_slice()
                } else {
                    &[]
                };
                let active_turn = self
                    .committing_prompt
                    .as_ref()
                    .or_else(|| self.running.as_ref().map(|run| &run.prompt_id));
                let bytes = self
                    .turn_ctx
                    .routes
                    .iter()
                    .chain(added.iter())
                    .chain(selected)
                    .fold(
                        std::mem::size_of::<super::CommittedConfig>()
                            + std::mem::size_of::<super::RouteSnapshot>(),
                        |size, route| {
                            size.saturating_add(super::config_commit::route_allocation_bound(
                                route, limit,
                            ))
                        },
                    )
                    .saturating_add(super::config_commit::endpoint_allocation_bound(
                        endpoint, limit,
                    ))
                    .saturating_add(chat::projection_allocation_bound(
                        &(
                            &self.turn_ctx.route_name,
                            &self.turn_ctx.provider_scope.model,
                            &self.turn_ctx.thinking_map,
                            active_turn,
                            disabled,
                        ),
                        limit,
                    ));
                let source = budget
                    .as_ref()
                    .map(|budget| budget.try_reserve(1, bytes))
                    .transpose()
                    .map_err(|_| "content budget exceeded")?;
                let mut endpoint = endpoint.clone();
                endpoint.accepts_images = self.turn_ctx.accepts_images;
                let routes = self
                    .turn_ctx
                    .routes
                    .iter()
                    .chain(added.iter())
                    .chain(selected)
                    .cloned()
                    .collect();
                let config = self.committed_config_with_endpoint(
                    endpoint,
                    disabled.clone(),
                    routes,
                    windows,
                );
                let mut failure = None;
                self.turn_ctx
                    .events
                    .prepare_event_reserved(
                        SessionEvent::ConfigCommitted {
                            config: Box::new(config),
                        },
                        source,
                        &mut failure,
                    )
                    .map_err(|_| "configuration notification admission failed".to_owned())
            });
        });
        result
    }

    fn fill_config_notification(&self, notification: &mut super::events::PreparedSessionEvent) {
        notification.fill_committed_config(|disabled| {
            // Only this actor replaces endpoint strings, routes and thinking
            // maps. During save, mailbox changes are deferred; runtime window
            // updates change scalars only. The source superset still pays this
            // exact post-commit allocation; disabled is the frozen paid view.
            let endpoint =
                super::in_effect_endpoint(&self.turn_ctx.sampler, self.turn_ctx.accepts_images);
            self.committed_config_with_endpoint(
                endpoint,
                disabled,
                self.turn_ctx.routes.clone(),
                self.turn_ctx.sampler.active_windows(),
            )
        });
    }

    pub(super) fn unavailable_providers(&self) -> std::collections::BTreeSet<String> {
        let provider = self
            .hub
            .disabled_providers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut result = std::collections::BTreeSet::new();
        provider(&mut |disabled| result = disabled.clone());
        result
    }

    async fn collect_safe_config_commands(&mut self) {
        let mut commands = std::mem::take(&mut self.deferred);
        let count = self.mailbox.len();
        for _ in 0..count {
            if let Ok(command) = self.mailbox.try_recv() {
                commands.push_back(command);
            }
        }
        for command in commands {
            match command {
                SessionCommand::SubmitConfig {
                    change,
                    cancel,
                    respond_to,
                } => self
                    .config_queue
                    .push_back(super::config_commit::PendingConfig {
                        change,
                        cancel,
                        reply: respond_to,
                    }),
                SessionCommand::ReplaceRoutes {
                    routes,
                    default_thinking_level,
                    origins,
                    respond_to,
                } => {
                    let _ = respond_to.send(
                        self.replace_route_catalog(routes, default_thinking_level, origins)
                            .await,
                    );
                }
                SessionCommand::SetSmallModel {
                    small_model,
                    respond_to,
                } => {
                    let _ = respond_to.send(self.apply_set_small_model(small_model));
                }
                other => self.deferred.push_back(other),
            }
        }
    }

    async fn config_io_control(&mut self, command: SessionCommand) {
        match command {
            SessionCommand::SubmitConfig {
                change,
                cancel,
                respond_to,
            } => self
                .config_queue
                .push_back(super::config_commit::PendingConfig {
                    change,
                    cancel,
                    reply: respond_to,
                }),
            SessionCommand::CancelForShutdown { respond_to } => {
                if self.committing_prompt.is_some() {
                    self.settlement_cancel = Some(true);
                }
                self.handle_shutdown_cancel(respond_to);
            }
            SessionCommand::Cancel {
                drop_queue,
                quiet_drop,
                respond_to,
            } => {
                if self.committing_prompt.is_some() {
                    self.settlement_cancel =
                        Some(self.settlement_cancel.unwrap_or(false) || drop_queue);
                }
                self.handle_cancel(drop_queue, quiet_drop, respond_to);
            }
            SessionCommand::InterruptAgent {
                command_pause,
                turn_id,
                respond_to,
            } => {
                if self.committing_prompt.is_some() {
                    self.deferred.push_back(SessionCommand::InterruptAgent {
                        command_pause,
                        turn_id,
                        respond_to,
                    });
                } else {
                    self.handle_agent_interrupt(turn_id, respond_to, command_pause);
                }
            }
            SessionCommand::CancelTurn {
                expected_turn_id,
                respond_to,
            } => {
                if self.committing_prompt.is_some() {
                    self.deferred.push_back(SessionCommand::CancelTurn {
                        expected_turn_id,
                        respond_to,
                    });
                } else {
                    self.handle_cancel_turn(expected_turn_id, respond_to).await;
                }
            }
            SessionCommand::ReadConfig { respond_to } => {
                let _ = respond_to.send(self.committed_config());
            }
            SessionCommand::SamplingBlocked { respond_to } => {
                let _ = respond_to.send(self.turn_ctx.sampling_blocked);
            }
            SessionCommand::Delete { respond_to } => {
                // The current worker may already have been taken out of self.running.
                // shutdown_session reads this durable intent even when its caller
                // completes before deferred commands are dispatched again.
                if self.delete_reply.is_none() {
                    self.delete_reply = Some(respond_to);
                } else {
                    let _ = respond_to.send(Err("session delete already in progress".into()));
                }
                self.exit_after_transition = true;
                self.merge_running_pending(PendingTurnTransition::Delete);
                if let Some(running) = &self.running {
                    running.cancel.cancel();
                    self.turn_ctx.cancel_active_requests(true);
                }
                self.deferred.push_front(SessionCommand::Shutdown);
            }
            command @ (SessionCommand::Shutdown
            | SessionCommand::ConfirmShutdown { .. }
            | SessionCommand::ConfirmShutdownWithReport { .. }) => {
                self.exit_after_transition = true;
                if let Some(running) = &self.running {
                    running.cancel.cancel();
                    self.turn_ctx.cancel_active_requests(true);
                }
                self.deferred.push_front(command);
            }
            other => self.deferred.push_back(other),
        }
    }

    async fn save_config_state(
        &mut self,
        stored: super::config_commit::StoredConfig,
    ) -> Result<(), String> {
        let save = super::config_commit::save(self.turn_ctx.chat.persistent_path(), stored);
        tokio::pin!(save);
        loop {
            tokio::select! {
                result = &mut save => return match result? {
                    super::config_commit::SaveOutcome::Durable => Ok(()),
                    super::config_commit::SaveOutcome::CommittedDirectorySyncFailed => {
                        self.config_durability_error = Some(super::CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED.into());
                        Ok(())
                    }
                },
                command = self.mailbox.recv() => match command {
                    Some(command) => self.config_io_control(command).await,
                    None => return Err("session closed".into()),
                }
            }
        }
    }

    async fn commit_permission_config(&mut self, pending: super::config_commit::PendingConfig) {
        let super::SessionConfigChange::PermissionMode(mode) = pending.change else {
            unreachable!()
        };
        if pending.cancel.is_cancelled() || pending.reply.is_closed() {
            let _ = pending.reply.send(Err("cancelled".into()));
            return;
        }
        let mut notification = match self
            .prepare_config_notification(&super::SessionConfigChange::PermissionMode(mode))
        {
            Ok(notification) => notification,
            Err(error) => {
                let _ = pending.reply.send(Err(error));
                return;
            }
        };
        let stored = super::config_commit::StoredConfig {
            mode,
            compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
            effort_auto: self.turn_ctx.effort_auto.load(Ordering::Acquire),
        };
        let mut result = self.save_config_state(stored).await.map(|()| {
            apply_permission_mode(self.turn_ctx.permission.as_ref(), mode);
            self.config_revision = self.config_revision.wrapping_add(1);
            self.fill_config_notification(&mut notification);
            notification.config().clone()
        });
        if result.is_ok() && self.turn_ctx.has_workspace_trust_source() {
            self.turn_ctx.publish_effective_permission_mode().await;
        }
        let mut failure = None;
        if result.is_ok() && notification.send(&mut failure).is_err() {
            self.turn_ctx.sampling_blocked = true;
            result = Err("configuration notification failed".into());
        }
        if let Some(error) = self.config_durability_error.take() {
            result = Err(error);
        }
        let _ = pending.reply.send(result);
    }

    /// Route persistence can wait on the writer. Cancellation remains a control
    /// lane even while the configuration transaction owns the safe point.
    pub(super) async fn append_config_route(
        &mut self,
        route: protocol::RouteItem,
    ) -> Result<(), String> {
        let chat = self.turn_ctx.chat.clone();
        self.await_config_route(chat.append_route(route))
            .await
            .map_err(|_| "route save failed".to_owned())
    }

    pub(super) async fn await_config_route(
        &mut self,
        append: impl std::future::Future<Output = chat::ChatResult<()>>,
    ) -> chat::ChatResult<()> {
        tokio::pin!(append);
        let mut listen = self.phase == CoreTurnPhase::CommittingConfig;
        loop {
            tokio::select! {
                result = &mut append => return result,
                command = self.mailbox.recv(), if listen => {
                    match command {
                        Some(command) => self.config_io_control(command).await,
                        None => listen = false,
                    }
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn await_config_commit_inject_pause(&mut self) {
        if !has_inject_pause(
            &self.turn_ctx.test_hooks.inject_pause,
            InjectPausePoint::ConfigCommit,
        ) {
            return;
        }
        let inject_pause = Arc::clone(&self.turn_ctx.test_hooks.inject_pause);
        let pause = await_inject_pause_slot(&inject_pause, InjectPausePoint::ConfigCommit);
        tokio::pin!(pause);
        loop {
            tokio::select! {
                _ = &mut pause => break,
                command = self.mailbox.recv() => match command {
                    Some(command) => self.config_io_control(command).await,
                    None => break,
                }
            }
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    async fn await_config_commit_inject_pause(&mut self) {}

    pub(super) async fn commit_pending_config(&mut self) {
        let previous_phase = self.phase;
        self.phase = CoreTurnPhase::CommittingConfig;
        self.await_config_commit_inject_pause().await;
        loop {
            self.collect_safe_config_commands().await;
            let Some(pending) = self.config_queue.pop_front() else {
                break;
            };
            if pending.cancel.is_cancelled() || pending.reply.is_closed() {
                let _ = pending.reply.send(Err("cancelled".into()));
                continue;
            }
            let mut notification = match self.prepare_config_notification(&pending.change) {
                Ok(notification) => notification,
                Err(error) => {
                    let _ = pending.reply.send(Err(error));
                    continue;
                }
            };
            let result = match pending.change {
                super::SessionConfigChange::Route { provider, model } => {
                    let (tx, rx) = oneshot::channel();
                    self.apply_set_route(provider, model, tx, || {
                        !pending.cancel.is_cancelled() && !pending.reply.is_closed()
                    })
                    .await;
                    rx.await
                        .unwrap_or_else(|_| Err("configuration commit failed".into()))
                        .map(|_| ())
                }
                super::SessionConfigChange::Effort(level) => {
                    let (tx, rx) = oneshot::channel();
                    self.apply_set_effort(level, tx).await;
                    rx.await
                        .unwrap_or_else(|_| Err("configuration commit failed".into()))
                }
                super::SessionConfigChange::EffortAuto(enabled) => {
                    let (tx, rx) = oneshot::channel();
                    self.apply_set_effort_auto(enabled, tx).await;
                    rx.await
                        .unwrap_or_else(|_| Err("configuration commit failed".into()))
                }
                super::SessionConfigChange::PermissionMode(mode) => {
                    let stored = super::config_commit::StoredConfig {
                        mode,
                        compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
                        effort_auto: self.turn_ctx.effort_auto.load(Ordering::Acquire),
                    };
                    match self.save_config_state(stored).await {
                        Ok(()) => {
                            apply_permission_mode(self.turn_ctx.permission.as_ref(), mode);
                            if self.turn_ctx.has_workspace_trust_source() {
                                self.turn_ctx.publish_effective_permission_mode().await;
                            }
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                super::SessionConfigChange::Catalog { routes } => {
                    if !routes.is_empty() {
                        let providers: std::collections::BTreeSet<_> = routes
                            .iter()
                            .map(|route| route.route_name.clone())
                            .collect();
                        self.turn_ctx
                            .routes
                            .retain(|route| !providers.contains(&route.route_name));
                        self.turn_ctx.routes.extend(routes);
                        self.turn_ctx
                            .aux_model
                            .sync_catalog_routes(&self.turn_ctx.routes);
                    }
                    Ok(())
                }
                super::SessionConfigChange::AutoCompactThreshold(percent) => {
                    if percent != self.turn_ctx.sampler.auto_compact_threshold_percent()
                        && (!(10..=100).contains(&percent) || percent % 10 != 0)
                    {
                        Err("invalid compact threshold".into())
                    } else {
                        let stored = super::config_commit::StoredConfig {
                            mode: self.committed_config().mode,
                            compact_threshold: percent,
                            effort_auto: self.turn_ctx.effort_auto.load(Ordering::Acquire),
                        };
                        match self.save_config_state(stored).await {
                            Ok(()) => {
                                self.turn_ctx
                                    .sampler
                                    .set_auto_compact_threshold_percent(percent);
                                Ok(())
                            }
                            Err(error) => Err(error),
                        }
                    }
                }
            };
            let mut result = result.map(|()| {
                self.config_revision = self.config_revision.wrapping_add(1);
                self.fill_config_notification(&mut notification);
                notification.config().clone()
            });
            let mut failure = None;
            if result.is_ok() && notification.send(&mut failure).is_err() {
                self.turn_ctx.sampling_blocked = true;
                result = Err("configuration notification failed".into());
            }
            if let Some(error) = self.config_durability_error.take() {
                result = Err(error);
            }
            let _ = pending.reply.send(result);
        }
        self.phase = previous_phase;
    }

    pub(super) fn route_switch_busy(&self) -> bool {
        self.running.is_some()
            || (self.phase != CoreTurnPhase::CommittingConfig && !self.queued.is_empty())
            || self.has_reload_in_flight()
    }

    fn stored_thinking(&self) -> Option<protocol::ThinkingLevel> {
        *self
            .turn_ctx
            .thinking_level
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn store_thinking(&mut self, level: Option<protocol::ThinkingLevel>) {
        *self
            .turn_ctx
            .thinking_level
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = level;
    }

    pub(super) fn compute_route_transition(
        &self,
        snapshot: &RouteSnapshot,
    ) -> (
        bool,
        Option<protocol::ThinkingLevel>,
        protocol::RouteItem,
        Option<protocol::RouteItem>,
    ) {
        let same = self.turn_ctx.route_name == snapshot.route_name
            && self.turn_ctx.provider_scope.model == snapshot.model_id;
        // The route row only stores provider, model, and thinking. Updating
        // the endpoint on the current route normally needs no new row.
        let append_route = !same || self.turn_ctx.sampling_blocked;
        let thinking = if !append_route {
            clamp_retained_thinking(
                snapshot.reasoning,
                &snapshot.thinking_map,
                self.stored_thinking(),
            )
        } else if same {
            self.stored_thinking()
        } else {
            thinking_for_snapshot(snapshot, self.turn_ctx.default_thinking_level)
        };
        let previous = protocol::RouteItem {
            provider: self.turn_ctx.route_name.clone(),
            model: self.turn_ctx.provider_scope.model.clone(),
            thinking: self.stored_thinking(),
        };
        let saved = append_route.then(|| protocol::RouteItem {
            provider: snapshot.route_name.clone(),
            model: snapshot.model_id.clone(),
            thinking,
        });
        (append_route, thinking, previous, saved)
    }

    fn try_update_prepared_route_checked(
        &self,
        endpoint: sampler::EndpointUpdate,
        route_name: &str,
        preview: sampler::RoutePreview,
    ) -> Result<(), sampler::EndpointUpdateFailure> {
        #[cfg(any(test, feature = "test-support"))]
        if self
            .test_hooks
            .fail_next_route_preview_stale
            .swap(false, Ordering::SeqCst)
        {
            return Err(sampler::EndpointUpdateFailure::StalePreview);
        }
        #[cfg(any(test, feature = "test-support"))]
        if self
            .test_hooks
            .fail_next_route_endpoint_unconfirmed
            .swap(false, Ordering::SeqCst)
        {
            return Err(sampler::EndpointUpdateFailure::Unconfirmed);
        }
        self.turn_ctx
            .sampler
            .try_update_prepared_route(endpoint, route_name, preview)
    }

    fn trace_route_change(
        &self,
        old: &protocol::ProviderScope,
        route_changed: bool,
        trigger: &'static str,
    ) {
        let ctx = &self.turn_ctx;
        let current = &ctx.provider_scope;
        if ctx.sampling_blocked {
            tracing::warn!(target: "tandrio::session", kind = "model_switch_blocked",
                session_id = ctx.executor_session_id.as_str(), trigger,
                history_epoch = ctx.events.history_epoch());
        } else if old != current || route_changed {
            tracing::info!(target: "tandrio::session", kind = "model_switched",
                session_id = ctx.executor_session_id.as_str(), trigger,
                history_epoch = ctx.events.history_epoch(),
                previous_backend = old.backend.as_str(), backend = current.backend.as_str(),
                model_changed = old.model != current.model, route_changed,
                provider_changed = old.provider_id != current.provider_id,
                context_window = ctx.sampler.known_context_window());
        }
    }

    pub(super) async fn publish_committed_route(
        &mut self,
        snapshot: RouteSnapshot,
        scope: protocol::ProviderScope,
        thinking: Option<protocol::ThinkingLevel>,
        refresh: Option<super::events::PreparedRouteRefresh>,
        route_outbox: &mut Option<super::events::RouteOutboxReservation>,
    ) -> Result<(), ()> {
        let accepts_images = snapshot.endpoint.accepts_images;
        publish_live(&self.turn_ctx.live_route, &snapshot, thinking);
        self.turn_ctx.thinking_map = snapshot.thinking_map;
        self.turn_ctx.reasoning = snapshot.reasoning;
        if !snapshot.reasoning && self.turn_ctx.effort_auto.swap(false, Ordering::AcqRel) {
            let stored = super::config_commit::StoredConfig {
                mode: self.committed_config().mode,
                compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
                effort_auto: false,
            };
            let _ = self.save_config_state(stored).await;
        }
        let old_scope = self.turn_ctx.provider_scope.clone();
        let old_images = self.turn_ctx.accepts_images;
        self.turn_ctx.accepts_images = accepts_images;
        self.store_thinking(thinking);
        let route_changed = self.turn_ctx.route_name != snapshot.route_name;
        self.turn_ctx.route_name = snapshot.route_name;
        self.turn_ctx.provider_scope = scope;
        if self.turn_ctx.provider_scope != old_scope || self.turn_ctx.accepts_images != old_images {
            self.turn_ctx.context_state.invalidate();
        }
        self.turn_ctx.sampling_blocked = false;
        self.sync_aux_live_slot();
        self.bind_catalog_provider_origin();
        self.turn_ctx.compact.clear_sticky();
        if let Some(refresh) = refresh {
            let windows = refresh.windows();
            if refresh.publish().is_err() {
                self.route_publication_unconfirmed = true;
                self.turn_ctx.sampling_blocked = true;
                self.trace_route_change(&old_scope, route_changed, "selection");
                return Err(());
            }
            self.windows_announced = true;
            self.last_published_windows = Some(windows);
        } else if self
            .note_windows_and_usage(true, route_outbox)
            .await
            .is_err()
        {
            self.route_publication_unconfirmed = true;
            self.turn_ctx.sampling_blocked = true;
            self.trace_route_change(&old_scope, route_changed, "selection");
            return Err(());
        }
        self.route_publication_unconfirmed = false;
        self.trace_route_change(&old_scope, route_changed, "selection");
        Ok(())
    }

    async fn apply_set_route(
        &mut self,
        route_name: String,
        model_id: String,
        respond_to: oneshot::Sender<Result<super::RouteChange, String>>,
        request_live: impl Fn() -> bool,
    ) {
        if self.unavailable_providers().contains(&route_name) {
            let _ = respond_to.send(Err("provider is disabled".into()));
            return;
        }
        if self.route_switch_busy() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        let snapshot = match self
            .turn_ctx
            .routes
            .iter()
            .find(|route| route.route_name == route_name && route.model_id == model_id)
            .cloned()
        {
            Some(snapshot) => snapshot,
            None => {
                let _ = respond_to.send(Err("unknown model".into()));
                return;
            }
        };
        let same = self.turn_ctx.route_name == route_name
            && self.turn_ctx.provider_scope.model == model_id;
        // Reserve both control slots before saving or changing the route. The
        // actual values still acquire their own processing/source claims.
        let mut route_outbox = match self.turn_ctx.events.reserve_route_outbox() {
            Ok(reservation) => reservation,
            Err(()) => {
                let _ = respond_to.send(Err("route notification budget exceeded".into()));
                return;
            }
        };
        let (append_route, thinking, previous, saved) = self.compute_route_transition(&snapshot);
        // Validate the target scope before appending a route.  An invalid
        // endpoint has no sampler side effects and needs no compensating row.
        let scope = match sampler::derive_provider_scope(
            snapshot.endpoint.api_backend,
            None,
            snapshot.model_id.clone(),
            &snapshot.endpoint.base_url,
        ) {
            Ok(scope) => scope,
            Err(_) => {
                let _ = respond_to.send(Err("model switch failed".into()));
                return;
            }
        };
        let ep = &snapshot.endpoint;
        if !self.turn_ctx.sampler.is_guarded()
            && ep.auth_scheme != protocol::AuthScheme::None
            && ep
                .api_key
                .as_deref()
                .is_none_or(|key| key.trim().is_empty())
        {
            let _ = respond_to.send(Err(format!(
                "no API key configured for {route_name}/{model_id}"
            )));
            return;
        }
        let unchanged = same
            && !self.turn_ctx.sampling_blocked
            && self.turn_ctx.reasoning == snapshot.reasoning
            && self.turn_ctx.thinking_map == snapshot.thinking_map
            && self.turn_ctx.sampler.current_endpoint() == snapshot.endpoint;
        if unchanged {
            self.bind_catalog_provider_origin();
            let _ = respond_to.send(Ok(super::RouteChange::Unchanged));
            return;
        }
        let mut preview = self
            .turn_ctx
            .sampler
            .preview_windows(&snapshot.route_name, &snapshot.endpoint);
        let mut refresh = if self.turn_ctx.events.has_processing() {
            let revision = self.turn_ctx.context_state.revision();
            let staged = match self.turn_ctx.chat.prepare_route_usage(saved).await {
                Ok(staged) => staged,
                Err(_) => {
                    let _ = respond_to.send(Err("route usage snapshot unavailable".into()));
                    return;
                }
            };
            let (tools, context) = super::context::surface(&self.turn_ctx);
            let projection = super::context::Projection {
                scope: scope.clone(),
                images: snapshot.endpoint.accepts_images,
                revision,
            };
            let valid = self.turn_ctx.context_state.matches(&projection);
            let req = super::context::project(
                &self.turn_ctx,
                &staged.context,
                scope.clone(),
                snapshot.endpoint.accepts_images,
                tools,
                &context,
            );
            let usage = req.ok().map(|req| {
                super::context::occupancy(
                    &staged.ledger,
                    valid,
                    snapshot.endpoint.accepts_images,
                    sampler::estimate_request_token_budget(&req),
                )
                .used
            });
            let refresh = match self.turn_ctx.events.prepare_route_refresh(
                preview.windows,
                usage,
                super::CacheUsageSnapshot::for_projection(&staged.ledger, valid),
                route_outbox.take().expect("reserved route output"),
            ) {
                Ok(refresh) => refresh,
                Err(()) => {
                    let _ = respond_to.send(Err("route notification budget exceeded".into()));
                    return;
                }
            };
            let committed = match staged.begin_commit(|| request_live() && !respond_to.is_closed())
            {
                Ok(committed) => committed,
                Err(chat::ChatError::PreconditionRejected) => {
                    let _ = respond_to.send(Err("cancelled".into()));
                    return;
                }
                Err(_) => {
                    let _ = respond_to.send(Err("route save failed".into()));
                    return;
                }
            };
            match self
                .await_config_route(async {
                    committed.await.map_err(|_| chat::ChatError::ActorClosed)?
                })
                .await
            {
                Ok(()) => {}
                Err(chat::ChatError::ActorClosed) => {
                    self.route_publication_unconfirmed = true;
                    self.turn_ctx.sampling_blocked = true;
                    let _ = respond_to.send(Err("route save unconfirmed".into()));
                    return;
                }
                Err(_) => {
                    let _ = respond_to.send(Err("route save failed".into()));
                    return;
                }
            }
            Some(refresh)
        } else {
            if !request_live() || respond_to.is_closed() {
                let _ = respond_to.send(Err("cancelled".into()));
                return;
            }
            if let Some(saved) = saved {
                if let Err(error) = self.append_config_route(saved).await {
                    let _ = respond_to.send(Err(error));
                    return;
                }
            }
            None
        };
        let mut retried_preview = false;
        let result = loop {
            let result = self.try_update_prepared_route_checked(
                snapshot.endpoint.clone(),
                &snapshot.route_name,
                preview,
            );
            if !matches!(result, Err(sampler::EndpointUpdateFailure::StalePreview))
                || retried_preview
            {
                break result;
            }
            retried_preview = true;
            drop(refresh.take());
            preview = self
                .turn_ctx
                .sampler
                .preview_windows(&snapshot.route_name, &snapshot.endpoint);
            if self.turn_ctx.events.has_processing() {
                let (items, ledger) = match self.turn_ctx.chat.model_context_usage_snapshot().await
                {
                    Ok(snapshot) => snapshot,
                    Err(_) => {
                        self.route_publication_unconfirmed = true;
                        self.turn_ctx.sampling_blocked = true;
                        let _ = respond_to.send(Err("route usage snapshot unavailable".into()));
                        return;
                    }
                };
                let revision = self.turn_ctx.context_state.revision();
                let (tools, context) = super::context::surface(&self.turn_ctx);
                let projection = super::context::Projection {
                    scope: scope.clone(),
                    images: snapshot.endpoint.accepts_images,
                    revision,
                };
                let valid = self.turn_ctx.context_state.matches(&projection);
                let usage = super::context::project(
                    &self.turn_ctx,
                    &items,
                    scope.clone(),
                    snapshot.endpoint.accepts_images,
                    tools,
                    &context,
                )
                .ok()
                .map(|req| {
                    super::context::occupancy(
                        &ledger,
                        valid,
                        snapshot.endpoint.accepts_images,
                        sampler::estimate_request_token_budget(&req),
                    )
                    .used
                });
                let reservation = match self.turn_ctx.events.reserve_route_outbox() {
                    Ok(Some(reservation)) => reservation,
                    _ => {
                        self.route_publication_unconfirmed = true;
                        self.turn_ctx.sampling_blocked = true;
                        let _ = respond_to.send(Err("route notification budget exceeded".into()));
                        return;
                    }
                };
                refresh = match self.turn_ctx.events.prepare_route_refresh(
                    preview.windows,
                    usage,
                    super::CacheUsageSnapshot::for_projection(&ledger, valid),
                    reservation,
                ) {
                    Ok(refresh) => Some(refresh),
                    Err(()) => {
                        self.route_publication_unconfirmed = true;
                        self.turn_ctx.sampling_blocked = true;
                        let _ = respond_to.send(Err("route notification budget exceeded".into()));
                        return;
                    }
                };
            }
        };
        match result {
            Ok(()) => {}
            Err(sampler::EndpointUpdateFailure::Unconfirmed) => {
                self.route_publication_unconfirmed = true;
                self.turn_ctx.sampling_blocked = true;
                let _ = respond_to.send(Err("sampler route switch unconfirmed".into()));
                return;
            }
            Err(sampler::EndpointUpdateFailure::Rejected(_)) => {
                if append_route {
                    self.finish_failed_switch(previous, respond_to).await;
                } else {
                    let _ = respond_to.send(Err("model switch failed".into()));
                }
                return;
            }
            Err(sampler::EndpointUpdateFailure::StalePreview) => {
                self.route_publication_unconfirmed = true;
                self.turn_ctx.sampling_blocked = true;
                let _ = respond_to.send(Err("sampler route preview is stale".into()));
                return;
            }
        }
        if self
            .publish_committed_route(snapshot, scope, thinking, refresh, &mut route_outbox)
            .await
            .is_err()
        {
            let _ = respond_to.send(Err("route notification unconfirmed".into()));
            return;
        }
        let _ = respond_to.send(Ok(super::RouteChange::Changed));
    }

    /// Returns true when the committed window changed and usage must be refreshed.
    fn note_runtime_windows(&mut self, route_committed: bool) -> Result<bool, ()> {
        let windows = self.turn_ctx.sampler.active_windows();
        self.turn_ctx.compact.sync_window(windows.known());
        let endpoint = self.turn_ctx.sampler.current_endpoint();
        let Some(slot) = self.turn_ctx.live_route.clone() else {
            return Ok(false);
        };
        let windows_changed = self
            .last_published_windows
            .is_some_and(|prev| prev != windows);
        let (changed, aligned) = {
            let mut live = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let aligned = super::route_endpoint_aligned(
                &self.turn_ctx.route_name,
                &self.turn_ctx.provider_scope.model,
                &live,
                &endpoint,
            );
            let live_changed = live.endpoint.context_window != windows.context_window
                || live.endpoint.max_completion_tokens != windows.max_completion_tokens;
            let changed = if !aligned {
                // A later window belongs to the route only after that route is committed.
                // The first announce is the sampler the session is already executing on.
                if self.windows_announced {
                    return Ok(false);
                }
                false
            } else if live_changed || windows_changed {
                live.endpoint.context_window = windows.context_window;
                live.endpoint.max_completion_tokens = windows.max_completion_tokens;
                true
            } else {
                false
            };
            (changed, aligned)
        };
        let first = !self.windows_announced;
        if !(changed || first || route_committed) {
            return Ok(false);
        }
        if changed {
            self.sync_aux_live_slot();
            self.publish_live_config();
        }
        self.windows_announced = true;
        self.last_published_windows = Some(windows);
        let event = SessionEvent::ModelWindows {
            context_window: windows.context_window,
            context_window_known: windows.context_window_known,
            max_completion_tokens: windows.max_completion_tokens,
        };
        if route_committed && aligned {
            self.turn_ctx
                .events
                .send_route_window(event)
                .map_err(|_| ())?;
        } else {
            self.turn_ctx.events.send(event).map_err(|_| ())?;
        }
        Ok(changed)
    }

    pub(super) async fn note_windows_and_usage(
        &mut self,
        route_committed: bool,
        reservation: &mut Option<super::events::RouteOutboxReservation>,
    ) -> Result<(), ()> {
        // Reproduce a same-model window change between route publication and
        // the following window reconciliation without relying on task timing.
        #[cfg(test)]
        if route_committed && self.turn_ctx.sampler.model() == "route-window-reconcile-fixture" {
            if let Some(slot) = &self.turn_ctx.live_route {
                slot.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .endpoint
                    .context_window = 1;
            }
        }
        // A route commit already published its window in the live slot.
        // Refresh usage even when the sampler and the committed slot agree.
        if self.note_runtime_windows(route_committed)? || route_committed {
            self.turn_ctx
                .emit_usage_with_route_origin(route_committed, reservation)
                .await?;
        }
        Ok(())
    }

    async fn finish_failed_switch(
        &mut self,
        previous: protocol::RouteItem,
        respond_to: oneshot::Sender<Result<super::RouteChange, String>>,
    ) {
        if self.append_config_route(previous).await.is_err() {
            self.turn_ctx.sampling_blocked = true;
            let _ = respond_to.send(Err("route save failed".into()));
            return;
        }
        let _ = respond_to.send(Err("model switch failed".into()));
    }

    async fn apply_set_effort(
        &mut self,
        level: protocol::ThinkingLevel,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if self.route_publication_unconfirmed {
            let _ = respond_to.send(Err(
                "route publication unconfirmed; reselect the route".into()
            ));
            return;
        }
        if !self.turn_ctx.reasoning {
            let _ = respond_to.send(Err("does not support reasoning".into()));
            return;
        }
        if !self.turn_ctx.thinking_map.contains_key(&level) {
            let _ = respond_to.send(Err("unknown effort".into()));
            return;
        }
        let was_auto = self.turn_ctx.effort_auto.load(Ordering::Acquire);
        if self.stored_thinking() == Some(level) {
            if was_auto {
                let stored = super::config_commit::StoredConfig {
                    mode: self.committed_config().mode,
                    compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
                    effort_auto: false,
                };
                if let Err(err) = self.save_config_state(stored).await {
                    let _ = respond_to.send(Err(err));
                    return;
                }
                self.turn_ctx.effort_auto.store(false, Ordering::Release);
                self.publish_effort_live();
            }
            let _ = respond_to.send(Ok(()));
            return;
        }
        let saved = protocol::RouteItem {
            provider: self.turn_ctx.route_name.clone(),
            model: self.turn_ctx.provider_scope.model.clone(),
            thinking: Some(level),
        };
        if self.append_config_route(saved).await.is_err() {
            let _ = respond_to.send(Err("route save failed".into()));
            return;
        }
        self.store_thinking(Some(level));
        // The new last row names this sampler's provider and model, so the
        // disk route and the sampler are aligned again.
        self.turn_ctx.sampling_blocked = false;
        if was_auto {
            let stored = super::config_commit::StoredConfig {
                mode: self.committed_config().mode,
                compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
                effort_auto: false,
            };
            if let Err(err) = self.save_config_state(stored).await {
                self.publish_effort_live();
                let _ = respond_to.send(Err(err));
                return;
            }
            self.turn_ctx.effort_auto.store(false, Ordering::Release);
        }
        self.publish_effort_live();
        let _ = respond_to.send(Ok(()));
    }

    async fn apply_set_effort_auto(
        &mut self,
        enabled: bool,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if self.route_publication_unconfirmed {
            let _ = respond_to.send(Err(
                "route publication unconfirmed; reselect the route".into()
            ));
            return;
        }
        if enabled && !self.turn_ctx.reasoning {
            let _ = respond_to.send(Err("does not support reasoning".into()));
            return;
        }
        let stored = super::config_commit::StoredConfig {
            mode: self.committed_config().mode,
            compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
            effort_auto: enabled,
        };
        if let Err(err) = self.save_config_state(stored).await {
            let _ = respond_to.send(Err(err));
            return;
        }
        self.turn_ctx.effort_auto.store(enabled, Ordering::Release);
        self.publish_effort_live();
        let _ = respond_to.send(Ok(()));
    }

    fn submit_idle_extension_op(
        &mut self,
        kind: ExtensionOperationKind,
        operation_id: String,
        respond_to: oneshot::Sender<Result<(), String>>,
        server: Option<String>,
    ) {
        if self.running.is_some() || self.extension_op.is_some() || self.has_reload_in_flight() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        if !self.turn_ctx.extensions.has_enabled_mcp_servers() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        self.start_extension_op(kind, Some(operation_id), Some(respond_to), server);
    }

    fn run_skills_reload(&mut self, respond_to: oneshot::Sender<Result<(), String>>) {
        if self.running.is_some() || self.extension_op.is_some() || self.has_reload_in_flight() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        let operation_id = uuid::Uuid::now_v7().to_string();
        let epoch = self.epoch;
        let scanned_epoch = self.turn_ctx.extensions.skills_dirty_epoch();
        let cancel = CancellationToken::new();
        let ops = self.turn_ctx.extensions.clone();
        let cmd_tx = self.cmd_tx.clone();
        let worker_id = operation_id.clone();
        // Completion is delivered through the mailbox. Dropping the handle detaches
        // the worker; epoch and cancellation checks reject stale reload results.
        let worker_cancel = cancel.clone();
        drop(tokio::spawn(async move {
            let result = if ops.discovery_source().is_some() {
                ops.reload_discovered(&worker_cancel).await
            } else {
                tokio::task::spawn_blocking(move || ops.reload_skills())
                    .await
                    .unwrap_or_else(|err| Err(format!("skills reload failed: {err}")))
            };
            let _ = cmd_tx.send(SessionCommand::SkillsReloadCompleted {
                operation_id: worker_id,
                epoch,
                result,
            });
        }));
        self.skills_reload = Some(InFlightSkillsReload {
            operation_id,
            epoch,
            scanned_epoch,
            cancel,
            respond_to,
            pending_result: None,
        });
    }

    fn cancel_skills_reload(&mut self) {
        let Some(op) = self.skills_reload.as_mut() else {
            return;
        };
        op.cancel.cancel();
        if op.pending_result.is_some() {
            let op = self.skills_reload.take().expect("pending skills reload");
            let _ = op.respond_to.send(Err("cancelled".into()));
        }
    }

    fn apply_skills_reload_completed(
        &mut self,
        operation_id: String,
        epoch: u64,
        result: Result<Arc<SkillCatalog>, String>,
    ) {
        let matches = self
            .skills_reload
            .as_ref()
            .is_some_and(|op| op.operation_id == operation_id);
        if !matches {
            return;
        }
        if self.skills_reload.as_ref().is_some_and(|op| {
            op.epoch != epoch || op.epoch != self.epoch || op.cancel.is_cancelled()
        }) {
            let op = self.skills_reload.take().expect("matched skills reload");
            let _ = op.respond_to.send(Err("cancelled".into()));
            return;
        }
        if self.running.is_some() {
            if let Some(op) = self.skills_reload.as_mut() {
                op.pending_result = Some(result);
            }
            return;
        }
        let op = self.skills_reload.take().expect("matched skills reload");
        self.finish_skills_reload(op, result);
    }

    fn flush_pending_skills_reload(&mut self) {
        if self.running.is_some() {
            return;
        }
        let Some(result) = self
            .skills_reload
            .as_mut()
            .and_then(|op| op.pending_result.take())
        else {
            return;
        };
        let op = self.skills_reload.take().expect("pending skills reload");
        self.finish_skills_reload(op, result);
    }

    fn prepare_commands_change(
        &self,
        catalog: &SkillCatalog,
        change: Option<(&str, bool)>,
    ) -> Result<super::events::PreparedSessionEvent, String> {
        super::reload::prepare_commands_change_event(&self.turn_ctx, catalog, change)
    }

    fn finish_skills_reload(
        &mut self,
        op: InFlightSkillsReload,
        result: Result<Arc<SkillCatalog>, String>,
    ) {
        if op.epoch != self.epoch || op.cancel.is_cancelled() {
            let _ = op.respond_to.send(Err("cancelled".into()));
            return;
        }
        if self.turn_ctx.extensions.skills_dirty()
            && op.scanned_epoch != self.turn_ctx.extensions.skills_dirty_epoch()
        {
            tracing::debug!(target: "tandrio::catalog", kind = "skills_refresh_skipped",
                session_id = self.turn_ctx.executor_session_id.as_str(),
                reason = "stale_scan", scanned_epoch = op.scanned_epoch);
            let _ = op.respond_to.send(Err(
                "skills changed while reload was in flight; retry".into()
            ));
            return;
        }
        match result {
            Ok(catalog) => {
                let res =
                    super::reload::publish_skills_for(&self.turn_ctx, catalog, None, "reload").map(
                        |_| {
                            let _ = self
                                .turn_ctx
                                .extensions
                                .clear_skills_dirty_if_epoch(op.scanned_epoch);
                        },
                    );
                let _ = op.respond_to.send(res);
            }
            Err(error) => {
                tracing::warn!(target: "tandrio::catalog", kind = "skills_refresh_failed",
                    session_id = self.turn_ctx.executor_session_id.as_str(),
                    generation = self.turn_ctx.extensions.skills_published(), trigger = "reload");
                let _ = op.respond_to.send(Err(error));
            }
        }
    }

    fn run_resources_reload(
        &mut self,
        local_prompt_id: Option<String>,
        respond_to: oneshot::Sender<Result<String, String>>,
    ) {
        let local_hold_mismatch = match (self.local_hold.as_deref(), local_prompt_id.as_deref()) {
            (Some(held), Some(req)) => held != req,
            (None, None) => false,
            _ => true,
        };
        if self.running.is_some()
            || self.holding_release.is_some()
            || local_hold_mismatch
            || self.waiting_user
            || !self.queued.is_empty()
            || self.exclusive_operation_active()
            || self.extension_op.is_some()
            || self.has_reload_in_flight()
        {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        let local_cancel_parent = if local_prompt_id.is_some() {
            match &self.local_finish {
                Some(LocalFinish::Pending(local_cancel)) => {
                    if local_cancel.is_cancelled() {
                        let _ = respond_to.send(Err("cancelled".into()));
                        return;
                    }
                    Some(local_cancel.clone())
                }
                Some(LocalFinish::Published) => {
                    let _ = respond_to.send(Err("cancelled".into()));
                    return;
                }
                None => None,
            }
        } else {
            None
        };
        let operation_id = uuid::Uuid::now_v7().to_string();
        let epoch = self.epoch;
        let cancel = local_cancel_parent
            .map(|tok| tok.child_token())
            .unwrap_or_else(CancellationToken::new);
        let ctx = self.turn_ctx.clone();
        let cmd_tx = self.cmd_tx.clone();
        let worker_id = operation_id.clone();
        let worker_cancel = cancel.clone();
        drop(tokio::spawn(async move {
            let agents_roles =
                super::reload::scan_agents_and_roles_candidate(&ctx, true, &worker_cancel).await;
            let skills_git_root = agents_roles
                .as_ref()
                .ok()
                .and_then(|cand| cand.as_ref())
                .map(|cand| cand.git_root.clone());
            let skills = ctx
                .extensions
                .scan_skills_strict_with_git_root(skills_git_root, &worker_cancel)
                .await;
            let _ = cmd_tx.send(SessionCommand::ReloadResourcesCompleted {
                operation_id: worker_id,
                epoch,
                agents_roles,
                skills,
            });
        }));
        self.resources_reload = Some(InFlightResourcesReload {
            operation_id,
            epoch,
            cancel,
            cancelled_keep_queue: false,
            respond_to,
            deferred_fork_snapshots: Vec::new(),
        });
    }

    fn cancel_resources_reload(&mut self, keep_queue: bool) {
        if let Some(op) = self.resources_reload.as_mut() {
            op.cancelled_keep_queue = keep_queue;
            op.cancel.cancel();
        }
    }

    async fn apply_resources_reload_completed(
        &mut self,
        operation_id: String,
        epoch: u64,
        agents_roles: Result<Option<super::reload::AgentsAndRolesCandidate>, String>,
        skills: Result<(u64, Arc<SkillCatalog>), String>,
    ) {
        let matches = self
            .resources_reload
            .as_ref()
            .is_some_and(|op| op.operation_id == operation_id);
        if !matches {
            return;
        }
        let op = self
            .resources_reload
            .take()
            .expect("matched resources reload");
        if op.epoch != epoch || op.epoch != self.epoch || op.cancel.is_cancelled() {
            let _ = op.respond_to.send(Err("cancelled".into()));
            for fork_tx in op.deferred_fork_snapshots {
                self.answer_fork_snapshot(fork_tx).await;
            }
            let _ = self.flush_idle_agent_inbox().await;
            let start_next = self.release_selected.is_some()
                || !op.cancelled_keep_queue
                || self.turn_ctx.resume_queue_after_cancel;
            if self.client_insert_pending {
                self.drain_pending_client_insert().await;
            } else {
                self.start_released_queue(start_next).await;
            }
            return;
        }

        let mut report = super::reload::ResourcesReloadReport::default();
        match agents_roles {
            Ok(Some(candidate)) => {
                match super::reload::commit_agents_and_roles(&self.turn_ctx, candidate).await {
                    Ok((agents_changed, roles_changed, agents_count, roles_count)) => {
                        report.agents_changed = agents_changed;
                        report.roles_changed = roles_changed;
                        report.agents_count = agents_count;
                        report.roles_count = roles_count;
                        if agents_changed || roles_changed {
                            self.turn_ctx.emit_usage().await;
                        }
                    }
                    Err(err) => report.errors.push(err),
                }
            }
            Ok(None) => {}
            Err(err) => report.errors.push(err),
        }

        match skills {
            Ok((scanned_epoch, catalog)) => {
                if self.turn_ctx.extensions.skills_dirty()
                    && scanned_epoch != self.turn_ctx.extensions.skills_dirty_epoch()
                {
                    report
                        .errors
                        .push("skills changed while reload was in flight; retry".into());
                } else {
                    match super::reload::publish_skills_for(
                        &self.turn_ctx,
                        catalog,
                        None,
                        "resources",
                    ) {
                        Ok((changed, count)) => {
                            report.skills_changed = changed;
                            report.skills_count = count;
                            let _ = self
                                .turn_ctx
                                .extensions
                                .clear_skills_dirty_if_epoch(scanned_epoch);
                        }
                        Err(err) => report.errors.push(err),
                    }
                }
            }
            Err(err) => report.errors.push(err),
        }

        if report.errors.is_empty() {
            sampler::invalidate_header_commands();
        } else {
            tracing::warn!(target: "tandrio::catalog", kind = "resources_reload_failed",
                session_id = self.turn_ctx.executor_session_id.as_str(),
                error_count = report.errors.len(), agents_changed = report.agents_changed,
                roles_changed = report.roles_changed, skills_changed = report.skills_changed);
        }
        let _ = op.respond_to.send(report.format_outcome());
        for fork_tx in op.deferred_fork_snapshots {
            self.answer_fork_snapshot(fork_tx).await;
        }
        let _ = self.flush_idle_agent_inbox().await;
        if self.client_insert_pending {
            self.drain_pending_client_insert().await;
        } else {
            self.start_released_queue(true).await;
        }
    }

    fn spawn_idle_skills_dirty_refresh(&self) {
        let ops = self.turn_ctx.extensions.clone();
        let cmd_tx = self.cmd_tx.clone();
        let epoch = self.epoch;
        let cancel = ops.lifetime_token();
        drop(tokio::spawn(async move {
            let res = ops.scan_skills_strict(&cancel).await;
            let (scanned_epoch, result) = match res {
                Ok((scanned_epoch, catalog)) => (scanned_epoch, Ok(catalog)),
                Err(err) => (ops.skills_dirty_epoch(), Err(err)),
            };
            let _ = cmd_tx.send(SessionCommand::SkillsDirtyRefreshCompleted {
                epoch,
                scanned_epoch,
                result,
            });
        }));
    }

    fn apply_skills_dirty_refresh_completed(
        &mut self,
        epoch: u64,
        scanned_epoch: u64,
        result: Result<Arc<SkillCatalog>, String>,
    ) {
        if epoch != self.epoch
            || self.running.is_some()
            || self.waiting_user
            || self.exclusive_operation_active()
            || self.has_reload_in_flight()
            || !self.turn_ctx.extensions.skills_dirty()
            || scanned_epoch != self.turn_ctx.extensions.skills_dirty_epoch()
        {
            return;
        }
        if let Ok(catalog) = result {
            if super::reload::publish_skills_catalog_and_commands(&self.turn_ctx, catalog, None)
                .is_ok()
            {
                let _ = self
                    .turn_ctx
                    .extensions
                    .clear_skills_dirty_if_epoch(scanned_epoch);
            }
        }
    }

    fn current_route_memory(&self) -> RouteMemoryState {
        memory_from_parts(
            self.turn_ctx.route_name.clone(),
            self.turn_ctx.provider_scope.clone(),
            self.turn_ctx.accepts_images,
            self.turn_ctx.reasoning,
            self.stored_thinking(),
            self.turn_ctx.thinking_map.clone(),
        )
    }

    fn sync_aux_live_slot(&self) {
        let snapshot = if let Some(slot) = &self.turn_ctx.live_route {
            slot.lock().unwrap_or_else(|p| p.into_inner()).clone()
        } else {
            self.effective_route()
        };
        self.turn_ctx.aux_model.sync_live_slot(&snapshot);
    }

    async fn apply_route_bind(&mut self, bind: RouteBind, origin: Option<ProviderOrigin>) {
        let old_scope = self.turn_ctx.provider_scope.clone();
        let old_images = self.turn_ctx.accepts_images;
        let route_changed = self.turn_ctx.route_name != bind.state.route_name;
        self.turn_ctx.route_name = bind.state.route_name;
        self.turn_ctx.provider_scope = bind.state.provider_scope;
        self.turn_ctx.accepts_images = bind.state.accepts_images;
        if self.turn_ctx.provider_scope != old_scope || self.turn_ctx.accepts_images != old_images {
            self.turn_ctx.context_state.invalidate();
        }
        self.turn_ctx.reasoning = bind.state.reasoning;
        if !self.turn_ctx.reasoning && self.turn_ctx.effort_auto.swap(false, Ordering::AcqRel) {
            let stored = super::config_commit::StoredConfig {
                mode: self.committed_config().mode,
                compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
                effort_auto: false,
            };
            let _ = self.save_config_state(stored).await;
        }
        self.turn_ctx.thinking_map = bind.state.thinking_map;
        self.store_thinking(bind.state.thinking);
        self.turn_ctx.sampling_blocked =
            bind.sampling_blocked || self.route_publication_unconfirmed;
        self.trace_route_change(&old_scope, route_changed, "rewind");
        if !bind.sampling_blocked {
            self.bind_provider_origin(origin);
            self.publish_bound_live();
        } else {
            self.sync_aux_live_slot();
        }
        for text in bind.notices {
            let _ = self.turn_ctx.events.send(SessionEvent::Notice { text });
        }
    }

    fn publish_bound_live(&self) {
        let state = self.current_route_memory();
        publish_in_effect(
            &self.turn_ctx.live_route,
            &self.turn_ctx.routes,
            self.turn_ctx.startup_route.as_ref(),
            &state,
            in_effect_endpoint(&self.turn_ctx.sampler, state.accepts_images),
        );
        self.sync_aux_live_slot();
    }

    fn publish_effort_live(&self) {
        let state = self.current_route_memory();
        publish_effort_level(
            &self.turn_ctx.live_route,
            &self.turn_ctx.routes,
            self.turn_ctx.startup_route.as_ref(),
            &state,
            in_effect_endpoint(&self.turn_ctx.sampler, state.accepts_images),
            &self.turn_ctx.sampler.model(),
        );
        self.sync_aux_live_slot();
        self.publish_live_config();
    }
}

pub(super) struct NestedLoopState {
    pub(super) cancel: CancellationToken,
    pub(super) include_compact: bool,
    pub(super) cancel_acks: Vec<oneshot::Sender<Vec<RestoredQueueItem>>>,
    pub(super) quiet_cancel_batch: Option<Vec<RestoredQueueItem>>,
    pub(super) shutting_down: bool,
    pub(super) mailbox_closed: bool,
    pub(super) delete_reply: Option<oneshot::Sender<Result<(), String>>>,
    pub(super) cancelled_keep_queue: bool,
}

impl NestedLoopState {
    pub(super) fn new(cancel: CancellationToken, include_compact: bool) -> Self {
        Self {
            cancel,
            include_compact,
            cancel_acks: Vec::new(),
            quiet_cancel_batch: None,
            shutting_down: false,
            mailbox_closed: false,
            delete_reply: None,
            cancelled_keep_queue: false,
        }
    }
}

impl SessionActor {
    fn handle_nested_shutdown(&mut self, state: &mut NestedLoopState) {
        self.handle_nested_shutdown_with_mode(state, true);
    }

    pub(super) fn handle_nested_shutdown_with_mode(
        &mut self,
        state: &mut NestedLoopState,
        allow_cancel: bool,
    ) {
        state.shutting_down = true;
        self.release_selected = None;
        self.fail_queue(TurnOutcome::Cancelled);
        self.publish_queue_state();
        if allow_cancel {
            state.cancel.cancel();
            if state.include_compact {
                self.turn_ctx.cancel_active_requests(true);
            }
        }
    }

    fn handle_nested_cancel(
        &mut self,
        state: &mut NestedLoopState,
        drop_queue: bool,
        quiet_drop: bool,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
    ) {
        self.handle_nested_cancel_with_mode(state, drop_queue, quiet_drop, respond_to, true);
    }

    pub(super) fn handle_nested_cancel_with_mode(
        &mut self,
        state: &mut NestedLoopState,
        drop_queue: bool,
        quiet_drop: bool,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
        allow_cancel: bool,
    ) {
        self.coordinator
            .lock()
            .unwrap()
            .set_auto_wake_suppressed(true);
        self.release_selected = None;
        self.cancel_pending_approval_guidance_entries(None);
        if let Some(LocalFinish::Pending(local_cancel)) = &self.local_finish {
            local_cancel.cancel();
        }
        if drop_queue {
            if quiet_drop {
                let dropped = self.quiet_drop_queue();
                state
                    .quiet_cancel_batch
                    .get_or_insert_with(Vec::new)
                    .extend(dropped);
            } else {
                self.fail_queue(TurnOutcome::Cancelled);
                state.quiet_cancel_batch = None;
            }
            self.publish_queue_state();
        } else {
            self.queue_edit_hold = None;
            state.cancelled_keep_queue = true;
            self.publish_queue_state();
        }
        if allow_cancel {
            self.cancel_extension_op();
            state.cancel.cancel();
            if state.include_compact {
                self.turn_ctx.cancel_active_requests(true);
            }
        }
        state.cancel_acks.push(respond_to);
    }

    /// Dispatches mailbox commands common to nested compact/switch loops.
    /// Returns `Some(cmd)` for operation-specific route/config/extension commands.
    pub(super) async fn handle_nested_common_command(
        &mut self,
        nested: &mut NestedLoopState,
        cmd: Option<SessionCommand>,
        fork_snapshots: &mut Vec<oneshot::Sender<Result<ForkSnapshot, String>>>,
        allow_cancel: bool,
    ) -> Option<SessionCommand> {
        match cmd {
            Some(SessionCommand::SubmitConfig {
                change,
                cancel,
                respond_to,
            }) => {
                self.config_queue
                    .push_back(super::config_commit::PendingConfig {
                        change,
                        cancel,
                        reply: respond_to,
                    });
                None
            }
            Some(SessionCommand::ReadConfig { respond_to }) => {
                let _ = respond_to.send(self.committed_config());
                None
            }
            Some(SessionCommand::SamplingBlocked { respond_to }) => {
                let _ = respond_to.send(self.turn_ctx.sampling_blocked);
                None
            }
            Some(SessionCommand::ContextSnapshot { respond_to }) => {
                let _ = respond_to.send(self.context_snapshot().await);
                None
            }
            None => {
                nested.mailbox_closed = true;
                self.handle_nested_shutdown_with_mode(nested, allow_cancel);
                None
            }
            Some(SessionCommand::Shutdown) => {
                self.handle_nested_shutdown_with_mode(nested, allow_cancel);
                None
            }
            Some(SessionCommand::ConfirmShutdown { respond_to }) => {
                self.note_shutdown_reply(respond_to);
                self.handle_nested_shutdown_with_mode(nested, allow_cancel);
                None
            }
            Some(SessionCommand::ForkBarrier { respond_to, .. }) => {
                let _ = respond_to.send(Err("session is busy".into()));
                None
            }
            Some(SessionCommand::ConfirmShutdownWithReport { respond_to }) => {
                self.note_shutdown_with_report_reply(respond_to);
                self.handle_nested_shutdown_with_mode(nested, allow_cancel);
                None
            }
            Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                self.answer_snapshot(respond_to);
                None
            }
            Some(SessionCommand::SnapshotForFork { respond_to }) => {
                // The rewrite future is polled by this actor. Never wait on
                // a publication guard owned by that suspended future.
                if self
                    .turn_ctx
                    .bridge
                    .file_read_initialization()
                    .try_lock()
                    .is_err()
                {
                    fork_snapshots.push(respond_to);
                } else {
                    self.answer_fork_snapshot(respond_to).await;
                }
                None
            }
            Some(SessionCommand::DrainAgentInbox {
                wake_if_idle,
                turn_id,
                origin_message_id,
                execution_permit,
                accept,
            }) => {
                self.handle_drain_agent_inbox(
                    wake_if_idle,
                    turn_id,
                    origin_message_id,
                    execution_permit,
                    accept,
                    true,
                    nested.shutting_down,
                )
                .await;
                None
            }
            Some(SessionCommand::MarkSubagentTaint {
                reason,
                rollback,
                target_checkpoint,
                preserve,
                max_epoch,
                epoch_out,
                respond_to,
            }) => {
                self.answer_mark_subagent_taint(
                    reason,
                    rollback,
                    target_checkpoint,
                    preserve,
                    max_epoch,
                    epoch_out,
                    respond_to,
                )
                .await;
                None
            }
            Some(SessionCommand::PersistAcceptedBackgroundWakeTaint {
                checkpoint_id,
                respond_to,
            }) => {
                let res = self
                    .turn_ctx
                    .rewind
                    .persist_accepted_background_wake_taint(checkpoint_id)
                    .await
                    .map_err(|err| err.to_string());
                let _ = respond_to.send(res);
                None
            }
            Some(SessionCommand::SubmitSubagentPrompt {
                prompt_id,
                text,
                image_spans,
                route,
                accept,
                respond_to,
            }) => {
                self.admit_subagent_prompt(
                    prompt_id,
                    TurnRequest::Prompt {
                        text,
                        image_spans,
                        mention_source: MentionSource::Prompt,
                    },
                    route,
                    accept,
                    respond_to,
                    false,
                )
                .await;
                None
            }
            Some(SessionCommand::SubmitSubagentUserPrompt {
                prompt_id,
                text,
                image_spans,
                skill,
                expected_running_turn_id,
                steer_only,
                execution_permit,
                accept,
                respond_to,
            }) => {
                self.admit_subagent_user_prompt(
                    prompt_id,
                    text,
                    image_spans,
                    skill,
                    expected_running_turn_id,
                    steer_only,
                    execution_permit,
                    accept,
                    respond_to,
                    false,
                )
                .await;
                None
            }
            Some(SessionCommand::CancelForShutdown { respond_to }) => {
                self.handle_nested_cancel_with_mode(nested, true, false, respond_to, allow_cancel);
                None
            }
            Some(SessionCommand::Cancel {
                drop_queue,
                quiet_drop,
                respond_to,
            }) => {
                self.handle_nested_cancel_with_mode(
                    nested,
                    drop_queue,
                    quiet_drop,
                    respond_to,
                    allow_cancel,
                );
                None
            }
            Some(SessionCommand::InterruptAgent {
                command_pause,
                turn_id,
                respond_to,
            }) => {
                self.handle_agent_interrupt(turn_id, respond_to, command_pause);
                None
            }
            Some(SessionCommand::CancelTurn {
                expected_turn_id,
                respond_to,
            }) => {
                self.handle_cancel_turn(expected_turn_id, respond_to).await;
                None
            }
            Some(SessionCommand::QueueRemove { prompt_id }) => {
                self.queue_remove(prompt_id).await;
                None
            }
            Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                self.queue_reorder(prompt_id, delta);
                None
            }
            Some(SessionCommand::QueueTake {
                prompt_id,
                respond_to,
            }) => {
                self.queue_take(prompt_id, respond_to).await;
                None
            }
            Some(SessionCommand::QueueBeginEdit { prompt_id }) => {
                self.queue_begin_edit(prompt_id);
                None
            }
            Some(SessionCommand::QueueAbortEdit { drain }) => {
                self.queue_abort_edit(drain).await;
                None
            }
            Some(SessionCommand::QueueEdit {
                prompt_id,
                text,
                image_spans,
                drain,
            }) => {
                self.queue_edit(
                    prompt_id,
                    text,
                    image_spans,
                    QueueEditMode::Preserve { drain },
                )
                .await;
                None
            }
            Some(SessionCommand::QueueEditDeferred {
                prompt_id,
                text,
                image_spans,
            }) => {
                self.queue_edit(prompt_id, text, image_spans, QueueEditMode::Deferred)
                    .await;
                None
            }
            Some(SessionCommand::QueueSendNow { prompt_id }) => {
                self.queue_send_now(prompt_id, false).await;
                None
            }
            Some(SessionCommand::QueueInterrupt {
                prompt_id,
                expected_target,
            }) => {
                self.queue_interrupt(prompt_id, expected_target).await;
                None
            }
            Some(SessionCommand::QueueSteer {
                prompt_id,
                expected_target,
            }) => {
                self.queue_steer(prompt_id, expected_target);
                None
            }
            Some(
                cmd @ (SessionCommand::CheckBackgroundTurn { .. }
                | SessionCommand::ClaimBackgroundInput { .. }
                | SessionCommand::CommitBackgroundTurn { .. }),
            ) => {
                self.nack_unprocessed(cmd);
                None
            }
            Some(SessionCommand::LeasePendingSteers {
                target,
                close_if_empty,
                respond_to,
            }) => {
                self.lease_pending_steers(target, respond_to, false, close_if_empty);
                None
            }
            Some(SessionCommand::ResolveSteerLease {
                lease_id,
                persisted_prompt_ids,
                reason,
            }) => {
                if self
                    .resolve_steer_lease(lease_id, persisted_prompt_ids, reason)
                    .await
                {
                    nested.shutting_down = true;
                    if allow_cancel {
                        nested.cancel.cancel();
                        if nested.include_compact {
                            self.turn_ctx.cancel_active_requests(true);
                        }
                    }
                }
                None
            }
            #[cfg(feature = "test-local-accepted")]
            Some(SessionCommand::InspectLocalAccepted {
                respond_to,
                exit_probe,
                finish_pause,
            }) => {
                self.inspect_local_accepted(respond_to, exit_probe, finish_pause);
                None
            }
            Some(SessionCommand::StartLocalQuery {
                prompt_id,
                text,
                cancel,
                respond_to,
            }) => {
                self.start_local_query(prompt_id, text, cancel, respond_to);
                None
            }
            Some(SessionCommand::InsertLocal {
                prompt_id,
                text,
                image_spans,
                client_submission,
                accepted_to,
            }) => {
                self.handle_insert_local(
                    prompt_id,
                    text,
                    image_spans,
                    client_submission,
                    accepted_to,
                )
                .await;
                None
            }
            Some(SessionCommand::FinishLocal {
                prompt_id,
                reply,
                respond_to,
            }) => {
                self.finish_local(prompt_id, reply, respond_to);
                None
            }
            Some(SessionCommand::ReleaseLocal {
                prompt_id,
                start_next,
            }) => {
                self.release_local(prompt_id, start_next).await;
                None
            }
            Some(SessionCommand::SkillClient {
                prompt_id,
                name,
                args,
                original_input,
                image_spans,
                client_submission,
                accepted_to,
                respond_to,
            }) => {
                self.handle_skill_client(ClientSkillRequest {
                    prompt_id,
                    name,
                    args,
                    original_input,
                    image_spans,
                    client_submission,
                    accepted_to,
                    respond_to,
                })
                .await;
                None
            }
            Some(SessionCommand::Prompt {
                prompt_id,
                text,
                image_spans,
                route,
                respond_to,
                accepted_to,
                client_submission,
            }) => {
                self.handle_prompt(PromptRequest {
                    prompt_id,
                    text,
                    image_spans,
                    route,
                    respond_to,
                    accepted_to,
                    client_submission,
                    start_if_idle: false,
                })
                .await;
                None
            }
            Some(SessionCommand::SkillPrompt {
                prompt_id,
                name,
                args,
                original_input,
                image_spans,
                respond_to,
            }) => {
                self.accept_skill_prompt(
                    prompt_id,
                    TurnRequest::Skill {
                        name,
                        args,
                        original_input,
                        image_spans,
                        scan_mentions: true,
                    },
                    respond_to,
                    false,
                )
                .await;
                None
            }
            Some(SessionCommand::GetItems { respond_to }) => {
                let result = self
                    .turn_ctx
                    .chat
                    .items()
                    .await
                    .map_err(|err| err.to_string());
                let _ = respond_to.send(result);
                None
            }
            Some(SessionCommand::Delete { respond_to }) => {
                nested.delete_reply = Some(respond_to);
                self.handle_nested_shutdown_with_mode(nested, allow_cancel);
                None
            }
            Some(SessionCommand::SetAutoCompactThreshold { percent }) => {
                self.turn_ctx
                    .sampler
                    .set_auto_compact_threshold_percent(percent);
                None
            }
            Some(SessionCommand::ReadAutoCompactThreshold { respond_to }) => {
                let _ = respond_to.send(self.turn_ctx.sampler.auto_compact_threshold_percent());
                None
            }
            #[cfg(test)]
            Some(SessionCommand::ScanAgentsAndRolesCandidateForTest {
                reload_roles,
                respond_to,
            }) => {
                let ctx = self.turn_ctx.clone();
                drop(tokio::spawn(async move {
                    let res = super::reload::scan_agents_and_roles_candidate(
                        &ctx,
                        reload_roles,
                        &CancellationToken::new(),
                    )
                    .await;
                    let _ = respond_to.send(res);
                }));
                None
            }
            Some(SessionCommand::SkillsReloadCompleted { .. })
            | Some(SessionCommand::ReloadResourcesCompleted { .. })
            | Some(SessionCommand::SkillsDirtyRefreshCompleted { .. }) => None,
            Some(SessionCommand::ListTasks { respond_to }) => {
                let snapshots = self.turn_ctx.bridge.tasks.record_snapshots();
                let _ = respond_to.send(Ok(snapshots));
                None
            }
            Some(SessionCommand::ReadTaskLogPage {
                task_id,
                offset,
                length,
                respond_to,
            }) => {
                let result = self
                    .turn_ctx
                    .bridge
                    .tasks
                    .read_task_log_page(&task_id, offset, length);
                let _ = respond_to.send(result);
                None
            }
            Some(SessionCommand::KillSessionTask {
                task_id,
                respond_to,
            }) => {
                let tasks = self.turn_ctx.bridge.tasks.clone();
                tokio::spawn(async move {
                    if tasks.snapshot(&task_id).is_none()
                        && tasks.record_snapshot(&task_id).is_none()
                    {
                        let _ = respond_to.send(Ok(tools::KillOutcome::NotFound));
                        return;
                    }
                    let outcome = tasks
                        .kill_with_origin(&task_id, tools::StopOrigin::User)
                        .await;
                    let _ = respond_to.send(Ok(outcome));
                });
                None
            }
            Some(SessionCommand::ExtensionCompleted {
                operation_id,
                epoch,
                generation,
                kind,
                result,
                status,
                next_generation,
            }) => {
                self.apply_extension_completed(
                    operation_id,
                    epoch,
                    generation,
                    kind,
                    result,
                    status,
                    next_generation,
                );
                None
            }
            Some(SessionCommand::ReleaseTurn { prompt_id }) => {
                self.release_turn(prompt_id).await;
                None
            }
            Some(other) => Some(other),
        }
    }
}

impl SessionActor {
    async fn poll_rewind(&mut self, target: Option<u64>) -> (bool, RewindReport) {
        let ctx = self.turn_ctx.clone();
        let current = self.current_route_memory();
        let provider_origins = self.catalog_provider_origins.clone();
        let startup_origin = self.startup_provider_origin.clone();
        let cancel = CancellationToken::new();
        let reconciliation_cancel = cancel.clone();
        let work = async move {
            await_rewind_test_hold(&ctx).await;
            let report = run_rewind(&ctx, target, &reconciliation_cancel).await;
            let mut origin = None;
            let bind = if report.message == "rewound" {
                let recorded = match ctx.chat.items().await {
                    Ok(items) => last_route(&items),
                    Err(_) => None,
                };
                origin = match recorded.as_ref() {
                    Some(recorded)
                        if ctx.routes.iter().any(|route| {
                            route.route_name == recorded.provider
                                && route.model_id == recorded.model
                        }) =>
                    {
                        provider_origins.get(&recorded.provider).cloned()
                    }
                    _ => startup_origin,
                };
                Some(bind_recorded_route(
                    &ctx.sampler,
                    &ctx.routes,
                    ctx.startup_route.as_ref(),
                    recorded.as_ref(),
                    ctx.default_thinking_level,
                    current,
                ))
            } else {
                None
            };
            let rewound_skills =
                if report.message == "rewound" && !reconciliation_cancel.is_cancelled() {
                    let rewound_git_root = if let Ok(Some(candidate)) =
                        super::reload::scan_agents_and_roles_candidate(
                            &ctx,
                            true,
                            &reconciliation_cancel,
                        )
                        .await
                    {
                        let git_root = candidate.git_root.clone();
                        let _ = super::reload::commit_agents_and_roles(&ctx, candidate).await;
                        Some(git_root)
                    } else {
                        None
                    };
                    ctx.extensions
                        .scan_skills_strict_with_git_root(rewound_git_root, &reconciliation_cancel)
                        .await
                        .ok()
                } else {
                    None
                };
            (report, bind, origin, rewound_skills)
        };
        tokio::pin!(work);
        let mut nested = NestedLoopState::new(cancel.clone(), false);
        enum PendingEffortChange {
            Fixed(protocol::ThinkingLevel, oneshot::Sender<Result<(), String>>),
            Auto(bool, oneshot::Sender<Result<(), String>>),
        }
        let mut pending_efforts: Vec<PendingEffortChange> = Vec::new();

        let mut fork_snapshots = Vec::new();
        self.nested_operation_active = true;
        let (report, bind, origin, rewound_skills) = loop {
            tokio::select! {
                finished = &mut work => break finished,
                Some(event) = self.task_event_rx.recv() => {
                    self.handle_task_event_sync(event);
                }
                cmd = self.mailbox.recv(), if !nested.shutting_down => match cmd {
                    Some(SessionCommand::SubmitConfig { change, cancel, respond_to }) => {
                        self.config_queue.push_back(super::config_commit::PendingConfig { change, cancel, reply: respond_to });
                    }
                    Some(SessionCommand::ReadConfig { respond_to }) => { let _ = respond_to.send(self.committed_config()); }
                    Some(SessionCommand::SamplingBlocked { respond_to }) => { let _ = respond_to.send(self.turn_ctx.sampling_blocked); }
                    Some(SessionCommand::ContextSnapshot { respond_to }) => { let _ = respond_to.send(self.context_snapshot().await); }

                    None => {
                        nested.mailbox_closed = true;
                        self.handle_nested_shutdown(&mut nested);
                    }
                    Some(SessionCommand::Shutdown) => {
                        self.handle_nested_shutdown(&mut nested);
                    }
                    Some(SessionCommand::ConfirmShutdown { respond_to }) => {
                        self.note_shutdown_reply(respond_to);
                        self.handle_nested_shutdown(&mut nested);
                    }
                    Some(SessionCommand::ForkBarrier { respond_to, .. }) => {
                        let _ = respond_to.send(Err("session is busy".into()));
                    }
                    Some(SessionCommand::ConfirmShutdownWithReport { respond_to }) => {
                        self.note_shutdown_with_report_reply(respond_to);
                        self.handle_nested_shutdown(&mut nested);
                    }
                    Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                        self.answer_snapshot(respond_to);
                    }
                    Some(SessionCommand::SnapshotForFork { respond_to }) => {
                        fork_snapshots.push(respond_to);
                    }
                    Some(SessionCommand::DrainAgentInbox {
                        wake_if_idle,
                        turn_id,
                        origin_message_id,
                        execution_permit,
                        accept,
                    }) => {
                        self.handle_drain_agent_inbox(
                            wake_if_idle,
                            turn_id,
                            origin_message_id,
                            execution_permit,
                            accept,
                            true,
                            nested.shutting_down,
                        )
                        .await;
                    }
                    Some(SessionCommand::MarkSubagentTaint {
                        reason,
                        rollback,
                        target_checkpoint,
                        preserve,
                        max_epoch,
                        epoch_out,
                        respond_to,
                    }) => {
                        self.answer_mark_subagent_taint(
                            reason,
                            rollback,
                            target_checkpoint,
                            preserve,
                            max_epoch,
                            epoch_out,
                            respond_to,
                        )
                        .await;
                    }
                    Some(SessionCommand::PersistAcceptedBackgroundWakeTaint {
                        checkpoint_id,
                        respond_to,
                    }) => {
                        let res = self
                            .turn_ctx
                            .rewind
                            .persist_accepted_background_wake_taint(checkpoint_id)
                            .await
                            .map_err(|err| err.to_string());
                        let _ = respond_to.send(res);
                    }
                    Some(SessionCommand::SubmitSubagentPrompt {
                        prompt_id,
                        text,
                        image_spans,
                        route,
                        accept,
                        respond_to,
                    }) => {
                        self.admit_subagent_prompt(
                            prompt_id,
                            TurnRequest::Prompt { text, image_spans, mention_source: MentionSource::Prompt },
                            route,
                            accept,
                            respond_to,
                            false,
                        )
                        .await;
                    }
                    Some(SessionCommand::SubmitSubagentUserPrompt {
                        prompt_id,
                        text,
                        image_spans,
                        skill,
                        expected_running_turn_id,
                        steer_only,
                        execution_permit,
                        accept,
                        respond_to,
                    }) => {
                        self.admit_subagent_user_prompt(
                            prompt_id,
                            text,
                            image_spans,
                            skill,
                            expected_running_turn_id,
                            steer_only,
                            execution_permit,
                            accept,
                            respond_to,
                            false,
                        )
                        .await;
                    }
                    Some(SessionCommand::CancelForShutdown { respond_to }) => {
                        self.handle_nested_cancel(&mut nested, true, false, respond_to);
                    }
                    Some(SessionCommand::Cancel {
                        drop_queue,
                        quiet_drop,
                        respond_to,
                    }) => {
                        self.handle_nested_cancel(&mut nested, drop_queue, quiet_drop, respond_to);
                    }
                    Some(SessionCommand::InterruptAgent {
                        command_pause,
                        turn_id,
                        respond_to,
                    }) => {
                        self.handle_agent_interrupt(turn_id, respond_to, command_pause);
                    }
                    Some(SessionCommand::CancelTurn {
                        expected_turn_id,
                        respond_to,
                    }) => {
                        self.handle_cancel_turn(expected_turn_id, respond_to).await;
                    }
                    Some(SessionCommand::QueueRemove { prompt_id }) => {
                        self.queue_remove(prompt_id).await;
                    }
                    Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                        self.queue_reorder(prompt_id, delta);
                    }
                    Some(SessionCommand::QueueTake { prompt_id, respond_to }) => {
                        self.queue_take(prompt_id, respond_to).await;
                    }
                    Some(SessionCommand::QueueBeginEdit { prompt_id }) => {
                        self.queue_begin_edit(prompt_id);
                    }
                    Some(SessionCommand::QueueAbortEdit { drain }) => {
                        self.queue_abort_edit(drain).await;
                    }
                    Some(SessionCommand::QueueEdit {
                        prompt_id,
                        text,
                        image_spans,
                        drain,
                    }) => {
                        self.queue_edit(prompt_id, text, image_spans, QueueEditMode::Preserve { drain }).await;
                    }
                    Some(SessionCommand::QueueEditDeferred {
                        prompt_id,
                        text,
                        image_spans,
                    }) => {
                        self.queue_edit(prompt_id, text, image_spans, QueueEditMode::Deferred).await;
                    }
                    Some(SessionCommand::QueueSendNow { prompt_id }) => {
                        self.queue_send_now(prompt_id, false).await;
                    }
                    Some(SessionCommand::QueueInterrupt { prompt_id, expected_target }) => {
                        self.queue_interrupt(prompt_id, expected_target).await;
                    }
                    Some(SessionCommand::QueueSteer { prompt_id, expected_target }) => {
                        self.queue_steer(prompt_id, expected_target);
                    }
                    Some(cmd @ (SessionCommand::CheckBackgroundTurn { .. }
                        | SessionCommand::ClaimBackgroundInput { .. }
                        | SessionCommand::CommitBackgroundTurn { .. })) => {
                        self.nack_unprocessed(cmd);
                    }
                    Some(SessionCommand::LeasePendingSteers {
                        target,
                        close_if_empty,
                        respond_to,
                    }) => {
                        self.lease_pending_steers(target, respond_to, false, close_if_empty);
                    }
                    Some(SessionCommand::ResolveSteerLease {
                        lease_id,
                        persisted_prompt_ids,
                        reason,
                    }) => {
                        if self.resolve_steer_lease(lease_id, persisted_prompt_ids, reason).await {
                            nested.cancel.cancel();
                            nested.shutting_down = true;
                        }
                    }
                    #[cfg(feature = "test-local-accepted")]
                    Some(SessionCommand::InspectLocalAccepted { respond_to, exit_probe, finish_pause }) => {
                        self.inspect_local_accepted(respond_to, exit_probe, finish_pause);
                    }
                    Some(SessionCommand::StartLocalQuery { prompt_id, text, cancel, respond_to }) => {
                        self.start_local_query(prompt_id, text, cancel, respond_to);
                    }
                    Some(SessionCommand::InsertLocal { prompt_id, text, image_spans, client_submission, accepted_to }) => {
                        self.handle_insert_local(prompt_id, text, image_spans, client_submission, accepted_to).await;
                    }
                    Some(SessionCommand::FinishLocal { prompt_id, reply, respond_to }) => {
                        self.finish_local(prompt_id, reply, respond_to);
                    }
                    Some(SessionCommand::ReleaseLocal { prompt_id, start_next }) => {
                        self.release_local(prompt_id, start_next).await;
                    }
                    Some(SessionCommand::SkillClient { prompt_id, name, args, original_input, image_spans, client_submission, accepted_to, respond_to }) => {
                        self.handle_skill_client(ClientSkillRequest { prompt_id, name, args, original_input, image_spans, client_submission, accepted_to, respond_to }).await;
                    }
                    Some(SessionCommand::Prompt {
                        prompt_id,
                        text,
                        image_spans,
                        route,
                        respond_to,
                        accepted_to,
                        client_submission,
                    }) => {
                        self.handle_prompt(PromptRequest {
                            prompt_id, text, image_spans, route, respond_to, accepted_to,
                            client_submission, start_if_idle: false,
                        })
                        .await;
                    }
                    Some(SessionCommand::SkillPrompt {
                        prompt_id,
                        name,
                        args,
                        original_input,
                        image_spans,
                        respond_to,
                    }) => {
                        self.accept_skill_prompt(
                            prompt_id,
                            TurnRequest::Skill {
                                name,
                                args,
                                original_input,
                                image_spans,
                                scan_mentions: true,
                            },
                            respond_to,
                            false,
                        )
                        .await;
                    }
                    Some(SessionCommand::Compact { respond_to, .. }) => {
                        self.trace_compaction_skipped("rewind");
                        let _ = respond_to.send(Err("rewind is already running".into()));
                    }
                    Some(SessionCommand::Rewind { respond_to, .. }) => {
                        let _ = respond_to.send(RewindReport::error("rewind is already running"));
                    }
                    Some(SessionCommand::GetItems { respond_to }) => {
                        let result = self.turn_ctx.chat.items().await.map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
                    }
                    Some(SessionCommand::Delete { respond_to }) => {
                        nested.delete_reply = Some(respond_to);
                        self.handle_nested_shutdown(&mut nested);
                    }
                    Some(SessionCommand::Reconnect { respond_to, .. })
                    | Some(SessionCommand::Reload { respond_to, .. })
                    | Some(SessionCommand::SkillsReload { respond_to, .. })
                    | Some(SessionCommand::SetSkillEnabled { respond_to, .. })
                    | Some(SessionCommand::SetModel { respond_to, .. })
                    => {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                    }
                    Some(SessionCommand::SetRoute { respond_to, .. }) => {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                    }
                    Some(SessionCommand::ReloadResources { respond_to, .. }) => {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                    }
                    Some(SessionCommand::SetEffort { level, respond_to }) => {
                        // Append is rejected while rewind holds the file. Apply after bind.
                        pending_efforts.push(PendingEffortChange::Fixed(level, respond_to));
                    }
                    Some(SessionCommand::SetEffortAuto {
                        enabled,
                        respond_to,
                    }) => {
                        pending_efforts.push(PendingEffortChange::Auto(enabled, respond_to));
                    }
                    Some(SessionCommand::ReplaceRoutes {
                        routes,
                        default_thinking_level,
                        origins,
                        respond_to,
                    }) => {
                        let _ = respond_to.send(self.replace_route_catalog(routes, default_thinking_level, origins).await);
                    }
                    Some(SessionCommand::SetSmallModel {
                        small_model,
                        respond_to,
                    }) => {
                        let _ = respond_to.send(self.apply_set_small_model(small_model));
                    }
                    Some(SessionCommand::SetAutoCompactThreshold { percent }) => {
                        self.turn_ctx
                            .sampler
                            .set_auto_compact_threshold_percent(percent);
                    }
                    Some(SessionCommand::ReadAutoCompactThreshold { respond_to }) => {
                        let _ = respond_to
                            .send(self.turn_ctx.sampler.auto_compact_threshold_percent());
                    }
                    #[cfg(test)]
                    Some(SessionCommand::ScanAgentsAndRolesCandidateForTest {
                        reload_roles,
                        respond_to,
                    }) => {
                        let ctx = self.turn_ctx.clone();
                        drop(tokio::spawn(async move {
                            let res = super::reload::scan_agents_and_roles_candidate(
                                &ctx,
                                reload_roles,
                                &CancellationToken::new(),
                            )
                            .await;
                            let _ = respond_to.send(res);
                        }));
                    }
                    Some(SessionCommand::SkillsReloadCompleted { .. })
                    | Some(SessionCommand::ReloadResourcesCompleted { .. })
                    | Some(SessionCommand::SkillsDirtyRefreshCompleted { .. }) => {}
                    Some(SessionCommand::ListTasks { respond_to }) => {
                        let snapshots = self.turn_ctx.bridge.tasks.record_snapshots();
                        let _ = respond_to.send(Ok(snapshots));
                    }
                    Some(SessionCommand::ReadTaskLogPage {
                        task_id,
                        offset,
                        length,
                        respond_to,
                    }) => {
                        let result = self
                            .turn_ctx
                            .bridge
                            .tasks
                            .read_task_log_page(&task_id, offset, length);
                        let _ = respond_to.send(result);
                    }
                    Some(SessionCommand::KillSessionTask { task_id, respond_to }) => {
                        let tasks = self.turn_ctx.bridge.tasks.clone();
                        tokio::spawn(async move {
                            if tasks.snapshot(&task_id).is_none()
                                && tasks.record_snapshot(&task_id).is_none()
                            {
                                let _ = respond_to.send(Ok(tools::KillOutcome::NotFound));
                                return;
                            }
                            let outcome =
                                tasks.kill_with_origin(&task_id, tools::StopOrigin::User).await;
                            let _ = respond_to.send(Ok(outcome));
                        });
                    }
                    Some(SessionCommand::ExtensionCompleted {
                        operation_id,
                        epoch,
                        generation,
                        kind,
                        result,
                        status,
                        next_generation,
                    }) => {
                        self.apply_extension_completed(
                            operation_id,
                            epoch,
                            generation,
                            kind,
                            result,
                            status,
                            next_generation,
                        );
                    }
                    Some(SessionCommand::ReleaseTurn { prompt_id }) => {
                        self.release_turn(prompt_id).await;
                    }
                },
            }
        };
        self.nested_operation_active = false;
        if !nested.shutting_down {
            if let Some(bind) = bind {
                self.apply_route_bind(bind, origin).await;
            }
            if report.message == "rewound" {
                if let Some((scanned_epoch, catalog)) = rewound_skills {
                    if super::reload::publish_skills_for(&self.turn_ctx, catalog, None, "rewind")
                        .is_ok()
                    {
                        let _ = self
                            .turn_ctx
                            .extensions
                            .clear_skills_dirty_if_epoch(scanned_epoch);
                    }
                }
            }
            for respond_to in fork_snapshots {
                self.answer_fork_snapshot(respond_to).await;
            }
            for pending in pending_efforts {
                match pending {
                    PendingEffortChange::Fixed(level, respond_to) => {
                        self.apply_set_effort(level, respond_to).await;
                    }
                    PendingEffortChange::Auto(enabled, respond_to) => {
                        self.apply_set_effort_auto(enabled, respond_to).await;
                    }
                }
            }
        } else {
            for respond_to in fork_snapshots {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            for pending in pending_efforts {
                let respond_to = match pending {
                    PendingEffortChange::Fixed(_, respond_to)
                    | PendingEffortChange::Auto(_, respond_to) => respond_to,
                };
                let _ = respond_to.send(Err("session shut down".into()));
            }
        }

        let batch = nested.quiet_cancel_batch.unwrap_or_default();
        for ack in nested.cancel_acks {
            let _ = ack.send(batch.clone());
        }
        if nested.shutting_down {
            if let Some(reply) = nested.delete_reply {
                self.delete_reply = Some(reply);
            }
            let clean = self.shutdown_session().await;
            return (clean || nested.mailbox_closed, report);
        }
        if report.message == "rewound" {
            self.refresh_live_epoch().await;
        }
        self.commit_pending_config().await;
        self.drain_task_events();
        let _ = self.flush_idle_agent_inbox().await;
        let start_next = self.release_selected.is_some()
            || !nested.cancelled_keep_queue
            || self.turn_ctx.resume_queue_after_cancel;
        self.start_released_queue(start_next).await;
        self.publish_queue_state();
        (false, report)
    }

    fn trace_compaction_skipped(&self, reason: &'static str) {
        tracing::info!(target: "tandrio::compaction", kind = "compaction_skipped",
            session_id = self.turn_ctx.executor_session_id.as_str(), trigger = "manual",
            history_epoch = self.turn_ctx.events.history_epoch(), reason);
    }

    async fn run_manual_compact(
        &mut self,
        focus: Option<String>,
        respond_to: oneshot::Sender<Result<bool, String>>,
    ) -> bool {
        let cancel = CancellationToken::new();
        let ctx = self.turn_ctx.clone();
        let sampling = match ctx.sampler.begin_execution() {
            Ok(sampler::TurnSampling::Native) => None,
            Ok(sampler::TurnSampling::Guarded(permit)) => Some(permit),
            Err(_) => {
                tracing::warn!(target: "tandrio::compaction", kind = "compaction_failed",
                    session_id = ctx.executor_session_id.as_str(), trigger = "manual",
                    history_epoch = ctx.events.history_epoch(), reason = "authentication");
                let _ = respond_to.send(Err("authentication required".into()));
                return false;
            }
        };
        let snapshot = ctx.extensions.turn_snapshot(&ctx.bridge);
        let extension_context = if ctx.inherited_fork_surface.is_some() {
            ""
        } else {
            &snapshot.extension_context
        };
        let images_omitted_emitted = AtomicBool::new(false);
        let work = compact_chat(
            &ctx,
            &cancel,
            focus.as_deref(),
            &snapshot.tools,
            extension_context,
            &images_omitted_emitted,
            sampling.as_ref(),
            CompactReason::Manual,
        );
        tokio::pin!(work);
        let mut nested = NestedLoopState::new(cancel.clone(), true);

        let mut fork_snapshots = Vec::new();
        self.nested_operation_active = true;
        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                Some(event) = self.task_event_rx.recv() => {
                    self.handle_task_event_sync(event);
                }
                cmd = self.mailbox.recv(), if !nested.shutting_down => {
                    if let Some(remaining) = self
                        .handle_nested_common_command(&mut nested, cmd, &mut fork_snapshots, true)
                        .await
                    {
                        match remaining {
                            SessionCommand::Compact { focus: _, respond_to } => {
                                self.trace_compaction_skipped("already_running");
                                let _ = respond_to.send(Err("compact is already running".into()));
                            }
                            SessionCommand::Rewind { respond_to, .. } => {
                                let _ = respond_to
                                    .send(RewindReport::error("compact is already running"));
                            }
                            SessionCommand::Reconnect { respond_to, .. }
                            | SessionCommand::Reload { respond_to, .. }
                            | SessionCommand::SkillsReload { respond_to, .. }
                            | SessionCommand::SetSkillEnabled { respond_to, .. }
                            | SessionCommand::SetModel { respond_to, .. } => {
                                let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                            }
                            SessionCommand::SetRoute { respond_to, .. } => {
                                let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                            }
                            SessionCommand::ReloadResources { respond_to, .. } => {
                                let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                            }
                            SessionCommand::SetEffort { level, respond_to } => {
                                self.apply_set_effort(level, respond_to).await;
                            }
                            SessionCommand::SetEffortAuto {
                                enabled,
                                respond_to,
                            } => {
                                self.apply_set_effort_auto(enabled, respond_to).await;
                            }
                            SessionCommand::ReplaceRoutes {
                                routes,
                                default_thinking_level,
                                origins,
                                respond_to,
                            } => {
                                let _ = respond_to.send(
                                    self.replace_route_catalog(
                                        routes,
                                        default_thinking_level,
                                        origins,
                                    )
                                    .await,
                                );
                            }
                            SessionCommand::SetSmallModel {
                                small_model,
                                respond_to,
                            } => {
                                let _ = respond_to.send(self.apply_set_small_model(small_model));
                            }
                            _ => unreachable!("handled by handle_nested_common_command"),
                        }
                    }
                }
            }
        };
        self.nested_operation_active = false;

        for respond_to in fork_snapshots {
            self.answer_fork_snapshot(respond_to).await;
        }
        match &result {
            Ok(CompactOutcome::Compacted {
                request_tokens,
                bound_window,
                ..
            }) => {
                self.turn_ctx.compact.clear_sticky();
                if bound_window.is_some_and(|w| *request_tokens > w) {
                    self.turn_ctx.compact.suppress_sticky_for(*bound_window);
                }
            }
            Ok(CompactOutcome::Failed {
                kind: CompactFailKind::Size,
                bound_window,
                ..
            }) => {
                self.turn_ctx.compact.suppress_sticky_for(*bound_window);
            }
            _ => {}
        }
        let command_result = match result {
            Ok(CompactOutcome::Compacted { .. }) => Ok(true),
            Ok(CompactOutcome::NothingToCompact) => Ok(false),
            Ok(CompactOutcome::Cancelled) => Err("compact cancelled".into()),
            Ok(CompactOutcome::Failed { message, .. }) => Err(message),
            Ok(CompactOutcome::Unconfirmed {
                id,
                message,
                terminal_undelivered,
                ..
            }) => Err(format_unconfirmed(id, message, terminal_undelivered)),
            Err(error) => Err(error.to_string()),
        };
        if !nested.shutting_down {
            let _ = self.flush_idle_agent_inbox().await;
        }
        let _ = respond_to.send(command_result);
        let batch = nested.quiet_cancel_batch.unwrap_or_default();
        for ack in nested.cancel_acks {
            let _ = ack.send(batch.clone());
        }

        if nested.shutting_down {
            if let Some(reply) = nested.delete_reply {
                self.delete_reply = Some(reply);
            }
            let clean = self.shutdown_session().await;
            return clean || nested.mailbox_closed;
        }
        self.commit_pending_config().await;
        let start_next = self.release_selected.is_some()
            || !nested.cancelled_keep_queue
            || self.turn_ctx.resume_queue_after_cancel;
        self.start_released_queue(start_next).await;
        self.publish_queue_state();
        false
    }

    pub(crate) async fn run(mut self) {
        if let Some(path) = self.turn_ctx.chat.persistent_path() {
            match tokio::fs::read(super::config_commit::sidecar(&path)).await {
                Ok(bytes) => {
                    match serde_json::from_slice::<super::config_commit::StoredConfig>(&bytes) {
                        Ok(config) => {
                            if self.restore_persisted_permission_mode {
                                apply_permission_mode(
                                    self.turn_ctx.permission.as_ref(),
                                    config.mode,
                                );
                            }
                            self.turn_ctx.effort_auto.store(
                                config.effort_auto && self.turn_ctx.reasoning,
                                Ordering::Release,
                            );
                            self.turn_ctx
                                .sampler
                                .set_auto_compact_threshold_percent(config.compact_threshold);
                        }
                        Err(_) => {
                            self.turn_ctx.sampling_blocked = true;
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    self.turn_ctx.sampling_blocked = true;
                }
            }
        }
        self.refresh_live_epoch().await;
        let snapshots = self
            .turn_ctx
            .bridge
            .tasks
            .log_store()
            .map(|store| store.recovered_snapshots())
            .unwrap_or_default();
        match self.turn_ctx.chat.task_history().await {
            Ok((items, view)) => {
                let registry = &self.turn_ctx.bridge.tasks;
                self.coordinator
                    .lock()
                    .unwrap()
                    .restore_with_view(&snapshots, &items, registry, &view);
                notify_quarantined_tasks(&self.turn_ctx);
                if !snapshots.is_empty() {
                    if let Some(store) = registry.log_store() {
                        if let Err(error) = store.sync_meta().await {
                            let _ = self.turn_ctx.events.send(SessionEvent::Error {
                                message: format!(
                                    "failed to persist restored background tasks: {error}"
                                ),
                            });
                        }
                    }
                }
            }
            Err(error) => {
                self.turn_ctx.bridge.tasks.close_admissions();
                let _ = self.turn_ctx.events.send(SessionEvent::Error {
                    message: format!("failed to restore background task history: {error}"),
                });
            }
        }
        // Resume restores the ledger from sidecar; header/status only paint after Usage.
        self.turn_ctx.emit_usage().await;
        if self.turn_ctx.has_workspace_trust_source() {
            self.turn_ctx.publish_effective_permission_mode().await;
        }
        let mut windows = self.turn_ctx.sampler.model_windows();
        windows.borrow_and_update();
        let _ = self.note_runtime_windows(false);
        let mut windows_open = true;
        let mut stop = false;
        // Keep the subscription across mailbox work. notify_waiters does not
        // retain a permit for a subscription created after the alert.
        let alerts = self.turn_ctx.bridge.tasks.stall_notify();
        let mut stalled = std::pin::pin!(alerts.notified());
        self.maybe_trigger_synthetic_wake().await;
        loop {
            if self.client_insert_pending {
                self.drain_pending_client_insert().await;
                continue;
            }
            let cmd = if let Some(cmd) = self.deferred.pop_front() {
                Some(cmd)
            } else if stop {
                break;
            } else {
                tokio::select! {
                    cmd = self.mailbox.recv() => cmd,
                    fin = self.finished_rx.recv() => {
                        let Some(finished) = fin else {
                            if self.begin_shutdown_or_delete(None).await {
                                stop = true;
                            }
                            continue;
                        };
                        if self.handle_turn_finished(finished).await {
                            stop = true;
                        }
                        continue;
                    }
                    Some(event) = self.task_event_rx.recv() => {
                        self.handle_task_event(event).await;
                        continue;
                    }
                    _ = &mut stalled => {
                        stalled.set(alerts.notified());
                        self.maybe_trigger_synthetic_wake().await;
                        continue;
                    }
                    _ = tokio::task::yield_now(), if self.wake_ready() => {
                        self.maybe_trigger_synthetic_wake().await;
                        continue;
                    }
                    changed = windows.changed(), if windows_open => {
                        match changed {
                            Ok(()) if !self.route_publication_unconfirmed => {
                                let _ = self.note_windows_and_usage(false, &mut None).await;
                            }
                            Ok(()) => {},
                            Err(_) => windows_open = false,
                        }
                        continue;
                    }
                }
            };
            if self.local_teardown_done {
                match cmd {
                    None
                    | Some(
                        SessionCommand::Shutdown
                        | SessionCommand::ConfirmShutdown { .. }
                        | SessionCommand::ConfirmShutdownWithReport { .. }
                        | SessionCommand::Delete { .. }
                        | SessionCommand::GetItems { .. }
                        | SessionCommand::ListTasks { .. }
                        | SessionCommand::ReadTaskLogPage { .. }
                        | SessionCommand::KillSessionTask { .. },
                    ) => {}
                    Some(other) => {
                        self.nack_unprocessed(other);
                        continue;
                    }
                }
            }
            match cmd {
                None => {
                    let _ = self.shutdown_session().await;
                    stop = true;
                }
                #[cfg(feature = "test-local-accepted")]
                Some(SessionCommand::InspectLocalAccepted {
                    respond_to,
                    exit_probe,
                    finish_pause,
                }) => {
                    self.inspect_local_accepted(respond_to, exit_probe, finish_pause);
                }
                Some(SessionCommand::StartLocalQuery {
                    prompt_id,
                    text,
                    cancel,
                    respond_to,
                }) => {
                    self.start_local_query(prompt_id, text, cancel, respond_to);
                }
                Some(SessionCommand::InsertLocal {
                    prompt_id,
                    text,
                    image_spans,
                    client_submission,
                    accepted_to,
                }) => {
                    self.handle_insert_local(
                        prompt_id,
                        text,
                        image_spans,
                        client_submission,
                        accepted_to,
                    )
                    .await;
                }
                Some(SessionCommand::FinishLocal {
                    prompt_id,
                    reply,
                    respond_to,
                }) => {
                    self.finish_local(prompt_id, reply, respond_to);
                }
                Some(SessionCommand::ReleaseLocal {
                    prompt_id,
                    start_next,
                }) => {
                    self.release_local(prompt_id, start_next).await;
                }
                Some(SessionCommand::SkillClient {
                    prompt_id,
                    name,
                    args,
                    original_input,
                    image_spans,
                    client_submission,
                    accepted_to,
                    respond_to,
                }) => {
                    self.handle_skill_client(ClientSkillRequest {
                        prompt_id,
                        name,
                        args,
                        original_input,
                        image_spans,
                        client_submission,
                        accepted_to,
                        respond_to,
                    })
                    .await;
                }
                Some(SessionCommand::Prompt {
                    prompt_id,
                    text,
                    image_spans,
                    route,
                    respond_to,
                    accepted_to,
                    client_submission,
                }) => {
                    self.handle_prompt(PromptRequest {
                        prompt_id,
                        text,
                        image_spans,
                        route,
                        respond_to,
                        accepted_to,
                        client_submission,
                        start_if_idle: true,
                    })
                    .await;
                }
                Some(SessionCommand::SkillPrompt {
                    prompt_id,
                    name,
                    args,
                    original_input,
                    image_spans,
                    respond_to,
                }) => {
                    if self.cancel_episode.is_some() {
                        self.capture_submit_during_episode(
                            prompt_id,
                            original_input,
                            image_spans,
                            respond_to,
                        );
                        continue;
                    }
                    self.max_turns_exhausted = false;
                    self.coordinator
                        .lock()
                        .unwrap()
                        .set_auto_wake_suppressed(false);
                    let request = TurnRequest::Skill {
                        name,
                        args,
                        original_input,
                        image_spans,
                        scan_mentions: true,
                    };
                    self.accept_skill_prompt(prompt_id, request, respond_to, true)
                        .await;
                }
                Some(SessionCommand::Compact { focus, respond_to }) => {
                    if self.extension_op.is_some() || self.has_reload_in_flight() {
                        self.trace_compaction_skipped("extensions_busy");
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                        continue;
                    }
                    if self.running.is_some()
                        || self.holding_release.is_some()
                        || !self.queued.is_empty()
                    {
                        self.trace_compaction_skipped("turn_pending");
                        let _ = respond_to
                            .send(Err("a turn or queued prompt is already pending".into()));
                        continue;
                    }
                    if self.run_manual_compact(focus, respond_to).await {
                        stop = true;
                    }
                }
                Some(SessionCommand::Rewind { target, respond_to }) => {
                    if self.extension_op.is_some() || self.has_reload_in_flight() {
                        let _ = respond_to.send(RewindReport::error(EXTENSION_BUSY));
                        continue;
                    }
                    if self.running.is_some()
                        || self.holding_release.is_some()
                        || !self.queued.is_empty()
                    {
                        let _ = respond_to.send(RewindReport::error(
                            "a turn or queued prompt is already pending",
                        ));
                        continue;
                    }
                    let guard = SessionOperationGuard::start(
                        self.turn_ctx.events.clone(),
                        SessionOperation::Rewinding,
                    );
                    let (stop_after, report) = self.poll_rewind(target).await;
                    if report.message == "rewound" {
                        self.waiting_user = waiting_user_pending(&self.turn_ctx.chat.path());
                        self.turn_ctx.emit_usage().await;
                        self.turn_ctx.compact.clear_sticky();
                    }
                    drop(guard);
                    let _ = respond_to.send(report);
                    if stop_after {
                        stop = true;
                    }
                }
                Some(SessionCommand::GetItems { respond_to }) => {
                    let result = self
                        .turn_ctx
                        .chat
                        .items()
                        .await
                        .map_err(|err| err.to_string());
                    let _ = respond_to.send(result);
                }
                Some(SessionCommand::Delete { respond_to }) => {
                    if self.begin_shutdown_or_delete(Some(respond_to)).await {
                        stop = true;
                    }
                }
                Some(SessionCommand::CancelForShutdown { respond_to }) => {
                    self.handle_shutdown_cancel(respond_to);
                }
                Some(SessionCommand::Cancel {
                    drop_queue,
                    quiet_drop,
                    respond_to,
                }) => {
                    self.handle_cancel(drop_queue, quiet_drop, respond_to);
                }
                Some(SessionCommand::InterruptAgent {
                    command_pause,
                    turn_id,
                    respond_to,
                }) => {
                    self.handle_agent_interrupt(turn_id, respond_to, command_pause);
                }
                Some(SessionCommand::CancelTurn {
                    expected_turn_id,
                    respond_to,
                }) => {
                    self.handle_cancel_turn(expected_turn_id, respond_to).await;
                }
                Some(SessionCommand::QueueRemove { prompt_id }) => {
                    self.queue_remove(prompt_id).await;
                }
                Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                    self.queue_reorder(prompt_id, delta);
                }
                Some(SessionCommand::QueueTake {
                    prompt_id,
                    respond_to,
                }) => {
                    self.queue_take(prompt_id, respond_to).await;
                }
                Some(SessionCommand::QueueBeginEdit { prompt_id }) => {
                    self.queue_begin_edit(prompt_id);
                }
                Some(SessionCommand::QueueAbortEdit { drain }) => {
                    self.queue_abort_edit(drain).await;
                }
                Some(SessionCommand::QueueEdit {
                    prompt_id,
                    text,
                    image_spans,
                    drain,
                }) => {
                    self.queue_edit(
                        prompt_id,
                        text,
                        image_spans,
                        QueueEditMode::Preserve { drain },
                    )
                    .await;
                }
                Some(SessionCommand::QueueEditDeferred {
                    prompt_id,
                    text,
                    image_spans,
                }) => {
                    self.queue_edit(prompt_id, text, image_spans, QueueEditMode::Deferred)
                        .await;
                }
                Some(SessionCommand::QueueSendNow { prompt_id }) => {
                    self.queue_send_now(prompt_id, true).await;
                }
                Some(SessionCommand::QueueInterrupt {
                    prompt_id,
                    expected_target,
                }) => {
                    self.queue_interrupt(prompt_id, expected_target).await;
                }
                Some(SessionCommand::QueueSteer {
                    prompt_id,
                    expected_target,
                }) => {
                    self.queue_steer(prompt_id, expected_target);
                }
                Some(SessionCommand::CheckBackgroundTurn {
                    request,
                    respond_to,
                }) => {
                    if !respond_to.is_closed() {
                        if self.has_active_lease_for_key(&request.turn.key)
                            && self.background_active(&request.turn.key, &request.session)
                        {
                            self.pending_checks
                                .push_back(SessionCommand::CheckBackgroundTurn {
                                    request,
                                    respond_to,
                                });
                        } else {
                            let _ = respond_to.send(self.check_background_turn(*request));
                        }
                    }
                }
                Some(SessionCommand::CommitBackgroundTurn { ticket, respond_to }) => {
                    if !respond_to.is_closed() {
                        let transfer = ticket.transfer.clone();
                        let answer = self.commit_background_turn(*ticket);
                        if let Some(transfer) =
                            transfer.filter(|_| matches!(answer, CommitAnswer::Transferred(_)))
                        {
                            self.publish_task_transfer(&transfer).await;
                        }
                        let _ = respond_to.send(answer);
                    }
                }
                Some(SessionCommand::ClaimBackgroundInput { input, respond_to }) => {
                    if !respond_to.is_closed() {
                        let _ = respond_to.send(self.claim_background_input(input));
                    }
                }
                Some(SessionCommand::LeasePendingSteers {
                    target,
                    close_if_empty,
                    respond_to,
                }) => {
                    self.lease_pending_steers(target, respond_to, true, close_if_empty);
                }
                Some(SessionCommand::ResolveSteerLease {
                    lease_id,
                    persisted_prompt_ids,
                    reason,
                }) => {
                    if self
                        .resolve_steer_lease(lease_id, persisted_prompt_ids, reason)
                        .await
                    {
                        stop = true;
                    }
                }
                Some(SessionCommand::Reconnect {
                    operation_id,
                    server,
                    respond_to,
                }) => {
                    self.submit_idle_extension_op(
                        ExtensionOperationKind::Reconnect,
                        operation_id,
                        respond_to,
                        server,
                    );
                }
                Some(SessionCommand::Reload {
                    operation_id,
                    respond_to,
                }) => {
                    self.submit_idle_extension_op(
                        ExtensionOperationKind::Reload,
                        operation_id,
                        respond_to,
                        None,
                    );
                }
                Some(SessionCommand::SkillsReload { respond_to, .. }) => {
                    self.run_skills_reload(respond_to);
                }
                Some(SessionCommand::ReloadResources {
                    local_prompt_id,
                    respond_to,
                    ..
                }) => {
                    self.run_resources_reload(local_prompt_id, respond_to);
                }
                Some(SessionCommand::SetSkillEnabled {
                    name,
                    enabled,
                    respond_to,
                }) => {
                    if self.running.is_some() || self.has_reload_in_flight() {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                        continue;
                    }
                    // normalize_skill_name keeps its capacity-sized buffer and
                    // trimmed result alive together before returning.
                    let _normalized_name_owner = match self
                        .turn_ctx
                        .events
                        .reserve_content(0, name.len().saturating_mul(2))
                    {
                        Ok(owner) => owner,
                        Err(()) => {
                            let _ = respond_to.send(Err("content budget exceeded".into()));
                            continue;
                        }
                    };
                    let normalized_name = skills::normalize_skill_name(&name);
                    let catalog = self.turn_ctx.extensions.skills();
                    let notification = match self
                        .prepare_commands_change(&catalog, Some((&normalized_name, enabled)))
                    {
                        Ok(notification) => notification,
                        Err(error) => {
                            let _ = respond_to.send(Err(error));
                            continue;
                        }
                    };
                    let before_surface = self
                        .turn_ctx
                        .extensions
                        .turn_snapshot(&self.turn_ctx.bridge);
                    self.turn_ctx.extensions.set_skill_enabled(&name, enabled);
                    self.turn_ctx
                        .extensions
                        .publish_skills(&self.turn_ctx.bridge);
                    let after_surface = self
                        .turn_ctx
                        .extensions
                        .turn_snapshot(&self.turn_ctx.bridge);
                    let changed = before_surface.extension_context
                        != after_surface.extension_context
                        || before_surface.tools.generation != after_surface.tools.generation
                        || before_surface.tools.definitions() != after_surface.tools.definitions();
                    if changed {
                        self.turn_ctx.context_state.invalidate();
                    }
                    tracing::info!(target: "tandrio::catalog", kind = "skills_catalog_refreshed",
                        session_id = self.turn_ctx.executor_session_id.as_str(),
                        history_epoch = self.turn_ctx.events.history_epoch(),
                        trigger = "toggle", generation = self.turn_ctx.extensions.skills_published(),
                        changed, enabled, count = after_surface.skills.len(),
                        enabled_count = after_surface.skills.skills().filter(|s| s.enabled).count());
                    let mut failure = None;
                    let result = notification
                        .send(&mut failure)
                        .map_err(|_| "command catalog delivery failed".to_owned());
                    let _ = respond_to.send(result);
                }
                Some(SessionCommand::SubmitConfig {
                    change,
                    cancel,
                    respond_to,
                }) => {
                    let pending = super::config_commit::PendingConfig {
                        change,
                        cancel,
                        reply: respond_to,
                    };
                    if matches!(
                        pending.change,
                        super::SessionConfigChange::PermissionMode(_)
                    ) && self.running.is_some()
                    {
                        self.commit_permission_config(pending).await;
                    } else {
                        self.config_queue.push_back(pending);
                        if self.running.is_none() {
                            self.commit_pending_config().await;
                        }
                    }
                }
                Some(SessionCommand::ReadConfig { respond_to }) => {
                    let _ = respond_to.send(self.committed_config());
                }
                Some(SessionCommand::SamplingBlocked { respond_to }) => {
                    let _ = respond_to.send(self.turn_ctx.sampling_blocked);
                }
                Some(SessionCommand::ContextSnapshot { respond_to }) => {
                    let _ = respond_to.send(self.context_snapshot().await);
                }
                Some(SessionCommand::SetModel {
                    model,
                    context_window,
                    max_completion_tokens,
                    respond_to,
                }) => {
                    self.apply_set_model(model, context_window, max_completion_tokens, respond_to);
                }
                Some(SessionCommand::SetRoute {
                    route_name,
                    model_id,
                    respond_to,
                }) => {
                    self.apply_set_route(route_name, model_id, respond_to, || true)
                        .await;
                }
                Some(SessionCommand::SetEffort { level, respond_to }) => {
                    self.apply_set_effort(level, respond_to).await;
                }
                Some(SessionCommand::SetEffortAuto {
                    enabled,
                    respond_to,
                }) => {
                    self.apply_set_effort_auto(enabled, respond_to).await;
                }
                Some(SessionCommand::ReplaceRoutes {
                    routes,
                    default_thinking_level,
                    origins,
                    respond_to,
                }) => {
                    let _ = respond_to.send(
                        self.replace_route_catalog(routes, default_thinking_level, origins)
                            .await,
                    );
                }
                Some(SessionCommand::SetSmallModel {
                    small_model,
                    respond_to,
                }) => {
                    let _ = respond_to.send(self.apply_set_small_model(small_model));
                }
                Some(SessionCommand::SetAutoCompactThreshold { percent }) => {
                    self.turn_ctx
                        .sampler
                        .set_auto_compact_threshold_percent(percent);
                }
                Some(SessionCommand::ReadAutoCompactThreshold { respond_to }) => {
                    let _ = respond_to.send(self.turn_ctx.sampler.auto_compact_threshold_percent());
                }
                #[cfg(test)]
                Some(SessionCommand::ScanAgentsAndRolesCandidateForTest {
                    reload_roles,
                    respond_to,
                }) => {
                    let ctx = self.turn_ctx.clone();
                    drop(tokio::spawn(async move {
                        let res = super::reload::scan_agents_and_roles_candidate(
                            &ctx,
                            reload_roles,
                            &CancellationToken::new(),
                        )
                        .await;
                        let _ = respond_to.send(res);
                    }));
                }
                Some(SessionCommand::SkillsReloadCompleted {
                    operation_id,
                    epoch,
                    result,
                }) => {
                    self.apply_skills_reload_completed(operation_id, epoch, result);
                }
                Some(SessionCommand::ReloadResourcesCompleted {
                    operation_id,
                    epoch,
                    agents_roles,
                    skills,
                }) => {
                    self.apply_resources_reload_completed(
                        operation_id,
                        epoch,
                        agents_roles,
                        skills,
                    )
                    .await;
                }
                Some(SessionCommand::SkillsDirtyRefreshCompleted {
                    epoch,
                    scanned_epoch,
                    result,
                }) => {
                    self.apply_skills_dirty_refresh_completed(epoch, scanned_epoch, result);
                }
                Some(SessionCommand::ExtensionCompleted {
                    operation_id,
                    epoch,
                    generation,
                    kind,
                    result,
                    status,
                    next_generation,
                }) => {
                    self.apply_extension_completed(
                        operation_id,
                        epoch,
                        generation,
                        kind,
                        result,
                        status,
                        next_generation,
                    );
                }
                Some(SessionCommand::ForkBarrier {
                    mut release,
                    respond_to,
                }) => {
                    if self.turn_ctx.bridge.tasks.has_active_tasks() {
                        let _ = respond_to
                            .send(Err("cannot fork while background tasks are running".into()));
                    } else if self.running.is_some()
                        || !self.queued.is_empty()
                        || !self.config_queue.is_empty()
                        || self.has_reload_in_flight()
                        || self.extension_op.is_some()
                        || self.committing_prompt.is_some()
                        || self.exit_after_transition
                    {
                        let _ = respond_to.send(Err("session is busy".into()));
                    } else {
                        let (done, received) = oneshot::channel();
                        let event = SessionEvent::ForkBarrier {
                            done: Arc::new(Mutex::new(Some(done))),
                        };
                        if self.turn_ctx.events.send(event).is_err() {
                            let _ = respond_to.send(Err("event barrier unavailable".into()));
                        } else {
                            let ready = tokio::select! {
                                biased;
                                _=&mut release=>{let _=respond_to.send(Err("fork cancelled".into()));continue;},
                                ready=tokio::time::timeout(std::time::Duration::from_secs(30),received)=>ready,
                            };
                            if matches!(ready, Ok(Ok(()))) {
                                if respond_to.send(Ok(())).is_ok() {
                                    let _ = release.await;
                                }
                            } else {
                                let _ = respond_to.send(Err("event barrier unconfirmed".into()));
                            }
                        }
                    }
                }
                Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                    self.answer_snapshot(respond_to);
                }
                Some(SessionCommand::SnapshotForFork { respond_to }) => {
                    if let Some(op) = self.resources_reload.as_mut() {
                        op.deferred_fork_snapshots.push(respond_to);
                    } else {
                        self.answer_fork_snapshot(respond_to).await;
                    }
                }
                Some(SessionCommand::DrainAgentInbox {
                    wake_if_idle,
                    turn_id,
                    origin_message_id,
                    execution_permit,
                    accept,
                }) => {
                    let resources_busy = self.resources_reload.is_some();
                    self.handle_drain_agent_inbox(
                        wake_if_idle,
                        turn_id,
                        origin_message_id,
                        execution_permit,
                        accept,
                        resources_busy,
                        false,
                    )
                    .await;
                }
                Some(SessionCommand::MarkSubagentTaint {
                    reason,
                    rollback,
                    target_checkpoint,
                    preserve,
                    max_epoch,
                    epoch_out,
                    respond_to,
                }) => {
                    self.answer_mark_subagent_taint(
                        reason,
                        rollback,
                        target_checkpoint,
                        preserve,
                        max_epoch,
                        epoch_out,
                        respond_to,
                    )
                    .await;
                }
                Some(SessionCommand::PersistAcceptedBackgroundWakeTaint {
                    checkpoint_id,
                    respond_to,
                }) => {
                    let res = self
                        .turn_ctx
                        .rewind
                        .persist_accepted_background_wake_taint(checkpoint_id)
                        .await
                        .map_err(|err| err.to_string());
                    let _ = respond_to.send(res);
                }
                Some(SessionCommand::SubmitSubagentPrompt {
                    prompt_id,
                    text,
                    image_spans,
                    route,
                    accept,
                    respond_to,
                }) => {
                    self.admit_subagent_prompt(
                        prompt_id,
                        TurnRequest::Prompt {
                            text,
                            image_spans,
                            mention_source: MentionSource::Prompt,
                        },
                        route,
                        accept,
                        respond_to,
                        true,
                    )
                    .await;
                }
                Some(SessionCommand::SubmitSubagentUserPrompt {
                    prompt_id,
                    text,
                    image_spans,
                    skill,
                    expected_running_turn_id,
                    steer_only,
                    execution_permit,
                    accept,
                    respond_to,
                }) => {
                    self.admit_subagent_user_prompt(
                        prompt_id,
                        text,
                        image_spans,
                        skill,
                        expected_running_turn_id,
                        steer_only,
                        execution_permit,
                        accept,
                        respond_to,
                        true,
                    )
                    .await;
                }
                Some(SessionCommand::ConfirmShutdown { respond_to }) => {
                    self.note_shutdown_reply(respond_to);
                    if self.begin_shutdown_or_delete(None).await {
                        stop = true;
                    }
                }
                Some(SessionCommand::ConfirmShutdownWithReport { respond_to }) => {
                    self.note_shutdown_with_report_reply(respond_to);
                    if self.begin_shutdown_or_delete(None).await {
                        stop = true;
                    }
                }
                Some(SessionCommand::ListTasks { respond_to }) => {
                    let snapshots = self.turn_ctx.bridge.tasks.record_snapshots();
                    let _ = respond_to.send(Ok(snapshots));
                }
                Some(SessionCommand::ReadTaskLogPage {
                    task_id,
                    offset,
                    length,
                    respond_to,
                }) => {
                    let result = self
                        .turn_ctx
                        .bridge
                        .tasks
                        .read_task_log_page(&task_id, offset, length);
                    let _ = respond_to.send(result);
                }
                Some(SessionCommand::KillSessionTask {
                    task_id,
                    respond_to,
                }) => {
                    let tasks = self.turn_ctx.bridge.tasks.clone();
                    tokio::spawn(async move {
                        if tasks.snapshot(&task_id).is_none()
                            && tasks.record_snapshot(&task_id).is_none()
                        {
                            let _ = respond_to.send(Ok(tools::KillOutcome::NotFound));
                            return;
                        }
                        let outcome = tasks
                            .kill_with_origin(&task_id, tools::StopOrigin::User)
                            .await;
                        let _ = respond_to.send(Ok(outcome));
                    });
                }
                Some(SessionCommand::Shutdown) => {
                    if self.begin_shutdown_or_delete(None).await {
                        stop = true;
                    }
                }
                Some(SessionCommand::ReleaseTurn { prompt_id }) => {
                    self.release_turn(prompt_id).await;
                }
            }
        }
        #[cfg(feature = "test-local-accepted")]
        if let Some(probe) = self.local_actor_exit_probe.take() {
            let _ = probe.send(());
        }
    }
}

fn waiting_user_pending(session_file: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(session_file) else {
        return false;
    };
    history_has_unconsumed_question(&text)
}

fn history_has_unconsumed_question(jsonl: &str) -> bool {
    jsonl.lines().any(|line| {
        serde_json::from_str::<protocol::ConversationItem>(line)
            .ok()
            .is_some_and(|item| {
                matches!(
                    item,
                    protocol::ConversationItem::ToolResult(result)
                        if result.control.as_ref().is_some_and(|control| !control.consumed)
                )
            })
    })
}

fn waiting_question_error(error: &chat::ChatError) -> &'static str {
    match error {
        chat::ChatError::PreconditionRejected => "provider access unavailable",
        chat::ChatError::ContentBudgetExceeded => "content budget exceeded",
        _ => "failed to consume the pending question",
    }
}

impl SessionActor {
    /// The provider and admission snapshot is owned and paid until the chat
    /// writer checks it immediately before the durable rename.
    async fn consume_waiting_question_checked(
        &mut self,
        immediate: Arc<super::ImmediateTurnCancel>,
    ) -> Result<sampler::TurnSampling, chat::ChatError> {
        let route_bytes = self.turn_ctx.route_name.len();
        let scope = &self.turn_ctx.provider_scope;
        let bytes = std::mem::size_of::<protocol::ProviderScope>()
            .saturating_add(scope.provider_id.len())
            .saturating_add(scope.model.len())
            .saturating_add(route_bytes.saturating_mul(2))
            .saturating_add(
                self.turn_ctx
                    .chat
                    .path()
                    .as_os_str()
                    .len()
                    .saturating_mul(2),
            )
            .saturating_add(512);
        let hold = self
            .turn_ctx
            .events
            .reserve_content(0, bytes)
            .map_err(|_| chat::ChatError::ContentBudgetExceeded)?;
        let route = self.turn_ctx.route_name.clone();
        let mut scope = self.turn_ctx.provider_scope.clone();
        if !route.is_empty() {
            scope.provider_id = route.clone();
        }
        let disabled = self.hub.disabled_providers.clone();
        let admission = self.hub.turn_admission.clone();
        let cancel_check = immediate.clone();
        let check = Arc::new(move || {
            let _paid_guard = &hold;
            if cancel_check.token.is_cancelled() {
                return false;
            }
            let reader = disabled.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut unavailable = false;
            reader(&mut |names| unavailable = names.contains(&route));
            if unavailable {
                return false;
            }
            let check = admission.lock().unwrap_or_else(|e| e.into_inner()).clone();
            check.as_ref().is_none_or(|check| check(&scope).is_ok())
        });
        let precheck = check.clone();
        let sampler = self.turn_ctx.sampler.clone();
        let claimed = Arc::new(Mutex::new(None));
        let claim = claimed.clone();
        let epoch = self
            .turn_ctx
            .chat
            .consume_waiting_questions_with_admission(
                move || precheck(),
                move || {
                    if !check() {
                        return false;
                    }
                    match sampler.begin_execution() {
                        Ok(sampling) => {
                            *claim.lock().unwrap_or_else(|e| e.into_inner()) = Some(sampling);
                            true
                        }
                        Err(_) => false,
                    }
                },
                move |from, to| immediate.commit(from, to),
            )
            .await?;
        let sampling = claimed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or(chat::ChatError::PreconditionRejected)?;
        if let Some(epoch) = epoch {
            self.turn_ctx.events.set_history_epoch(epoch);
        }
        self.waiting_user = false;
        Ok(sampling)
    }
}

#[cfg(test)]
mod waiting_record_tests {
    use super::history_has_unconsumed_question;

    #[test]
    fn pending_question_is_the_history_control() {
        let pending = r#"{"type":"tool_result","tool_call_id":"c","content":"wait","control":{"version":1,"question_id":"q","call_id":"c","message":"ask","consumed":false}}"#;
        assert!(history_has_unconsumed_question(pending));
        let consumed = pending.replace("\"consumed\":false", "\"consumed\":true");
        assert!(!history_has_unconsumed_question(&consumed));
        assert!(!history_has_unconsumed_question(
            r#"{"consumed":false,"question_id":"q","message":"sidecar"}"#
        ));
        assert!(!history_has_unconsumed_question(""));
    }
}

#[cfg(any(test, feature = "test-support"))]
async fn await_rewind_test_hold(ctx: &super::TurnCtx) {
    let hold = ctx
        .test_hooks
        .rewind_test_hold
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(hold) = hold {
        let release = hold.release.notified();
        tokio::pin!(release);
        release.as_mut().enable();
        hold.started.notify_one();
        release.await;
    }
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
async fn await_rewind_test_hold(_ctx: &super::TurnCtx) {}

fn is_user_queued_request(request: &TurnRequest) -> bool {
    matches!(
        request,
        TurnRequest::Prompt { .. } | TurnRequest::Skill { .. }
    )
}

fn is_user_queued(prompt: &QueuedPrompt) -> bool {
    !prompt.is_approval_guidance && is_user_queued_request(&prompt.request)
}

fn queued_text(prompt: &QueuedPrompt) -> String {
    match &prompt.request {
        TurnRequest::Prompt { text, .. } => text.clone(),
        TurnRequest::Skill { original_input, .. } => original_input.clone(),
        TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => String::new(),
    }
}

fn queued_image_spans(prompt: &QueuedPrompt) -> Vec<ImageSpan> {
    match &prompt.request {
        TurnRequest::Prompt { image_spans, .. } => image_spans.clone(),
        TurnRequest::Skill { image_spans, .. } => image_spans.clone(),
        TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => Vec::new(),
    }
}

fn turn_request_spans_ok(request: &TurnRequest) -> bool {
    match request {
        TurnRequest::Prompt {
            text, image_spans, ..
        } => protocol::validate_image_spans(text, image_spans).is_ok(),
        TurnRequest::Skill {
            original_input,
            image_spans,
            ..
        } => protocol::validate_image_spans(original_input, image_spans).is_ok(),
        TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => true,
    }
}

fn strip_image_spans(text: &str, spans: &[ImageSpan]) -> String {
    let mut out = text.to_string();
    for span in spans.iter().rev() {
        if span.start > span.end || span.end > out.len() {
            continue;
        }
        if !out.is_char_boundary(span.start) || !out.is_char_boundary(span.end) {
            continue;
        }
        out.replace_range(span.start..span.end, "");
        collapse_meeting_whitespace(&mut out, span.start);
    }
    out.trim().to_string()
}

fn collapse_meeting_whitespace(text: &mut String, at: usize) {
    let at = at.min(text.len());
    if !text.is_char_boundary(at) {
        return;
    }
    let mut left = at;
    while left > 0 {
        let ch = match text[..left].chars().next_back() {
            Some(ch) => ch,
            None => break,
        };
        if !ch.is_whitespace() {
            break;
        }
        left -= ch.len_utf8();
    }
    let mut right = at;
    while right < text.len() {
        let ch = match text[right..].chars().next() {
            Some(ch) => ch,
            None => break,
        };
        if !ch.is_whitespace() {
            break;
        }
        right += ch.len_utf8();
    }
    if left < at && right > at {
        text.replace_range(left..right, " ");
    }
}

fn edited_skill_args(name: &str, input: &str) -> String {
    super::mentions::skill_arguments(name, input).to_owned()
}

fn deferred_queue_id(id: &str) -> String {
    let mut value = String::with_capacity(id.len() + "-run".len());
    value.push_str(id);
    value.push_str("-run");
    value
}

fn queue_request_parts(request: &TurnRequest) -> (&str, &[ImageSpan]) {
    match request {
        TurnRequest::Prompt {
            text, image_spans, ..
        } => (text, image_spans),
        TurnRequest::Skill {
            original_input,
            image_spans,
            ..
        } => (original_input, image_spans),
        TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => ("", &[]),
    }
}

fn queued_prompt_view(prompt: &QueuedPrompt) -> QueuedPromptView {
    let text = queued_text(prompt);
    let kind = match &prompt.request {
        TurnRequest::Prompt { .. } => QueuedKind::Prompt,
        TurnRequest::Skill { .. } => QueuedKind::Skill,
        TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => QueuedKind::Prompt,
    };
    QueuedPromptView {
        prompt_id: prompt.prompt_id.clone(),
        preview: first_line_truncated(&text, 80),
        text,
        image_spans: queued_image_spans(prompt),
        kind,
        inject: prompt.inject_target.is_some(),
        leased: prompt.lease_id.is_some(),
    }
}
fn queue_row_bytes(id: &str, request: &TurnRequest) -> usize {
    let (text, images) = queue_request_parts(request);
    std::mem::size_of::<QueuedPromptView>()
        + id.len()
        + text.len()
        + preview_line(text, 80).len()
        + images
            .iter()
            .map(|image| {
                std::mem::size_of::<ImageSpan>()
                    + image.id.len()
                    + image.placeholder.len()
                    + match &image.image {
                        protocol::ImageRef::Path { path } => path.len(),
                        protocol::ImageRef::Url { url } => url.len(),
                    }
            })
            .sum::<usize>()
}
fn queue_request_view(
    id: &str,
    request: &TurnRequest,
    inject: bool,
    leased: bool,
) -> QueuedPromptView {
    let (text, images) = queue_request_parts(request);
    QueuedPromptView {
        prompt_id: id.to_owned(),
        preview: first_line_truncated(text, 80),
        text: text.to_owned(),
        image_spans: images.to_vec(),
        kind: if matches!(request, TurnRequest::Prompt { .. }) {
            QueuedKind::Prompt
        } else {
            QueuedKind::Skill
        },
        inject,
        leased,
    }
}
fn preview_line(text: &str, max_chars: usize) -> &str {
    let line = text
        .lines()
        .map(str::trim_start)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let end = line
        .char_indices()
        .nth(max_chars)
        .map_or(line.len(), |(index, _)| index);
    &line[..end]
}
fn task_display_label(text: &str) -> String {
    tools::clamp_display_text(&tools::redact_display_text(text), 4096)
}

fn first_line_truncated(text: &str, max_chars: usize) -> String {
    preview_line(text, max_chars).to_owned()
}

#[derive(Debug)]
pub(super) enum NoticeFlush {
    Empty,
    InFlight(tokio::sync::watch::Receiver<()>),
    Committed {
        receipt: protocol::BackgroundTaskNoticeReceipt,
        bytes: usize,
    },
    BudgetBlocked,
    WriteFailed {
        delivery_id: String,
        task_ids: Vec<String>,
        error: String,
    },
}

#[derive(Debug)]
pub(super) struct InputNoticeFlush {
    pub committed: Vec<String>,
    pub undelivered: Vec<String>,
    pub stop: NoticeFlush,
}

pub(super) async fn flush_turn_notices(ctx: &super::TurnCtx) {
    let fixed = {
        let c = ctx.tasks_coordinator.lock().unwrap();
        if !ctx.finish_policy.blocks() {
            c.pending_tasks()
        } else {
            c.input_tasks()
        }
    };
    if fixed.is_empty() {
        return;
    }
    let budget = if !ctx.finish_policy.blocks() {
        super::tasks::DEFAULT_MAX_NOTICE_BYTES
    } else {
        ctx.events.budget().map_or(usize::MAX, |b| {
            let s = b.snapshot();
            s.max_bytes.saturating_sub(s.bytes)
        })
    };
    let report = dispatch_task_notices(ctx, fixed, budget, !ctx.finish_policy.blocks()).await;
    let reason = match report.stop {
        NoticeFlush::WriteFailed {
            delivery_id,
            task_ids,
            error,
        } => format!(
            "failed to append background task notice: {error} ({delivery_id}, {} tasks)",
            task_ids.len()
        ),
        NoticeFlush::BudgetBlocked => "background task notice budget exhausted".to_owned(),
        _ => return,
    };
    let _ = ctx.events.send(SessionEvent::Error {
        message: format!(
            "{reason}; {} committed, {} pending",
            report.committed.len(),
            report.undelivered.len()
        ),
    });
}

pub(super) async fn flush_required_notices(
    ctx: &TurnCtx,
    ids: Vec<String>,
) -> Result<(), TurnOutcome> {
    let budget = ctx.events.budget().map_or(usize::MAX, |b| {
        let s = b.snapshot();
        s.max_bytes.saturating_sub(s.bytes)
    });
    let report = dispatch_task_notices(ctx, ids, budget, false).await;
    match report.stop {
        NoticeFlush::WriteFailed { error, .. } => Err(TurnOutcome::Error {
            message: format!("failed to append background task notice: {error}"),
        }),
        _ if !report.undelivered.is_empty() => Err(TurnOutcome::Error {
            message: "background task notice budget exhausted".into(),
        }),
        _ => Ok(()),
    }
}

async fn dispatch_task_notices(
    ctx: &TurnCtx,
    ids: Vec<String>,
    budget: usize,
    interactive_root: bool,
) -> InputNoticeFlush {
    flush_notice_batches(
        &ctx.tasks_coordinator,
        &ctx.chat,
        &ctx.bridge.tasks,
        ids,
        budget,
        interactive_root,
        true,
    )
    .await
}

/// Exercise the first attempt in isolation, e.g. to reopen a failed writer
/// before the second attempt.
#[cfg(test)]
pub(super) async fn flush_input_notices(
    coordinator: &Mutex<super::tasks::SessionTaskCoordinator>,
    chat: &chat::ChatStateHandle,
    tasks: &tools::TaskRegistry,
    fixed: Vec<String>,
    budget: usize,
    interactive_root: bool,
) -> InputNoticeFlush {
    flush_notice_batches(
        coordinator,
        chat,
        tasks,
        fixed,
        budget,
        interactive_root,
        false,
    )
    .await
}

async fn flush_notice_batches(
    coordinator: &Mutex<super::tasks::SessionTaskCoordinator>,
    chat: &chat::ChatStateHandle,
    tasks: &tools::TaskRegistry,
    mut fixed: Vec<String>,
    mut budget: usize,
    interactive_root: bool,
    retry: bool,
) -> InputNoticeFlush {
    let mut committed = Vec::new();
    let mut retried = None;
    let stop = loop {
        let result =
            flush_pending_task_notices(coordinator, chat, tasks, &fixed, budget, interactive_root)
                .await;
        let before = fixed.len();
        {
            let state = coordinator.lock().unwrap();
            fixed.retain(|id| match state.get_task(id).map(|r| &r.delivery) {
                Some(super::DeliveryState::Delivered { .. }) => {
                    committed.push(id.clone());
                    false
                }
                Some(super::DeliveryState::Pending | super::DeliveryState::Reserved { .. }) => true,
                _ => false,
            });
        }
        match result {
            // A successful receipt lookup can settle a write even though
            // the append returned an error. Do not resend a committed row.
            NoticeFlush::WriteFailed { .. } if fixed.is_empty() => break NoticeFlush::Empty,
            NoticeFlush::WriteFailed {
                delivery_id,
                ref task_ids,
                ..
            } if retry
                && retried.as_ref() != Some(&delivery_id)
                && !task_ids.iter().any(|id| {
                    coordinator
                        .lock()
                        .unwrap()
                        .get_task(id)
                        .is_some_and(|t| t.delivery_exhausted)
                }) =>
            {
                // Same membership and ID. The coordinator also bounds retries
                // across dispatches, e.g. after a cancellation or tool race.
                retried = Some(delivery_id);
            }
            NoticeFlush::InFlight(mut settled) if !fixed.is_empty() => {
                if settled.changed().await.is_err() {
                    break NoticeFlush::Empty;
                }
            }
            NoticeFlush::Committed { bytes, ref receipt }
                if !interactive_root
                    && !fixed.is_empty()
                    && fixed.len() < before
                    && !receipt.task_ids.is_empty() =>
            {
                budget = budget.saturating_sub(bytes);
            }
            other => break other,
        }
    };
    InputNoticeFlush {
        committed,
        undelivered: fixed,
        stop,
    }
}

/// If the supervisor drops a pending write, keep its identity for a receipt
/// check on the next input. The chat actor may already have accepted the row.
struct PendingNotice<'a> {
    coordinator: &'a Mutex<super::tasks::SessionTaskCoordinator>,
    task_ids: &'a [String],
    delivery_id: &'a str,
    settled: bool,
}

impl Drop for PendingNotice<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.coordinator
            .lock()
            .unwrap()
            .rollback_reservation(self.task_ids, self.delivery_id);
    }
}

/// Reserve and settle at most one batch. The chat guard also serializes tool
/// commits, so a query that wins the guard removes its IDs before reservation.
pub(super) async fn flush_pending_task_notices(
    coordinator: &Mutex<super::tasks::SessionTaskCoordinator>,
    chat: &chat::ChatStateHandle,
    tasks: &tools::TaskRegistry,
    fixed: &[String],
    budget: usize,
    interactive_root: bool,
) -> NoticeFlush {
    let _delivery = chat.lock_task_delivery().await;
    // Receipt lookup is read-only and precedes all budget checks. Compaction
    // can remove a committed row while its NoticeBook entry remains valid.
    let retries = {
        let c = coordinator.lock().unwrap();
        if let Some(wait) = c.in_flight() {
            return NoticeFlush::InFlight(wait);
        }
        let mut batches = BTreeMap::<String, Vec<String>>::new();
        for id in fixed {
            if let Some(delivery_id) = c.get_task(id).and_then(|r| r.failed_delivery_id.as_ref()) {
                batches
                    .entry(delivery_id.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
        batches
    };
    for (delivery_id, task_ids) in retries {
        match chat
            .lookup_background_task_notice(&delivery_id, &task_ids)
            .await
        {
            Ok(Some(seq)) => {
                coordinator
                    .lock()
                    .unwrap()
                    .reconcile_retry(&delivery_id, &task_ids, seq, tasks)
            }
            Ok(None) => {}
            Err(err) => {
                return NoticeFlush::WriteFailed {
                    delivery_id,
                    task_ids,
                    error: err.to_string(),
                }
            }
        }
    }
    let (draft, task_ids) = {
        let mut c = coordinator.lock().unwrap();
        if let Some(wait) = c.in_flight() {
            return NoticeFlush::InFlight(wait);
        }
        if !fixed.iter().any(|id| {
            c.get_task(id)
                .is_some_and(|r| matches!(r.delivery, super::DeliveryState::Pending))
        }) {
            return NoticeFlush::Empty;
        }
        let Some(batch) = c.reserve_from(
            fixed,
            super::tasks::DEFAULT_MAX_NOTICE_ENTRIES,
            budget,
            interactive_root,
        ) else {
            return NoticeFlush::BudgetBlocked;
        };
        batch
    };
    let delivery_id = draft.delivery_id.clone();
    let bytes =
        serde_json::to_vec(&draft).unwrap_or_default().len() + super::tasks::NOTICE_SEQ_BYTES;
    let mut pending = PendingNotice {
        settled: false,
        coordinator,
        task_ids: &task_ids,
        delivery_id: &delivery_id,
    };
    let result = chat.append_background_task_notice(draft).await;
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(err) => {
            // The JSONL row can be committed even though updating meta failed.
            // Settle that exact row before allowing a competing tool proof.
            if let Ok(Some(seq)) = chat
                .lookup_background_task_notice(&delivery_id, &task_ids)
                .await
            {
                let mut c = coordinator.lock().unwrap();
                let anchor = c.last_committed_prompt_index();
                c.commit_batch_delivered(&task_ids, &delivery_id, seq, anchor, tasks);
                pending.settled = true;
            }
            drop(pending);
            return if matches!(err, chat::ChatError::ContentBudgetExceeded) {
                NoticeFlush::BudgetBlocked
            } else {
                NoticeFlush::WriteFailed {
                    delivery_id,
                    task_ids,
                    error: err.to_string(),
                }
            };
        }
    };
    let mut c = coordinator.lock().unwrap();
    let anchor = c.last_committed_prompt_index();
    c.commit_batch_delivered(
        &receipt.task_ids,
        &receipt.delivery_id,
        receipt.notice_seq,
        anchor,
        tasks,
    );
    pending.settled = true;
    NoticeFlush::Committed { receipt, bytes }
}

impl Drop for SessionActor {
    fn drop(&mut self) {
        if let Some(turn_id) = self.active_turn_for_drop.take() {
            if let Ok(mut turn) = self.turn_ctx.current_turn_id.lock() {
                if turn.as_deref() == Some(turn_id.as_str()) {
                    *turn = None;
                }
            }
            if let Some(taint) = &self.turn_ctx.caller_taint {
                taint.note_turn_finished(&turn_id);
            }
            let failure = TurnOutcome::Error {
                message: "session actor exited mid-turn".into(),
            };
            let frozen = self.running.as_mut().map(|run| {
                run.worker_abort.abort();
                Self::freeze_worker_exit(&self.turn_ctx, run, failure.clone())
            });
            let finalized = frozen.map(|frozen| {
                let outcome = match &frozen.candidate {
                    TurnOutcome::Completed { .. } | TurnOutcome::Empty => failure.clone(),
                    original => original.clone(),
                };
                self.finalize_turn(frozen, outcome)
            });
            let outcome = finalized.as_ref().map_or(failure, |r| r.outcome.clone());
            self.finish_turn_diagnostics(&turn_id, &outcome);
            let report = finalized.and_then(|r| r.frozen.report.clone());
            let _ = self
                .turn_ctx
                .events
                .send_turn_ended_with_report(&turn_id, &outcome, report);
            if let Some(reply) = self.running.as_mut().and_then(|r| r.prompt_reply.take()) {
                let _ = reply.send(outcome.clone());
            }
            self.emit_turn_ended_hook(&turn_id, &outcome);
            if let Some(drainer) = &self.turn_ctx.inbox_drainer {
                let _ = drainer.on_turn_finished_and_claim_next(&turn_id, &outcome, false, true);
            }
        }
        self.turn_ctx.events.close_reports();
        let remaining: Vec<_> = self.queued.drain(..).collect();
        for queued in remaining {
            if matches!(queued.request, TurnRequest::AgentWake { .. })
                || queued.is_approval_guidance
                || queued.execution_permit.is_some()
            {
                self.settle_dropped_queued_turn(
                    queued,
                    TurnOutcome::Error {
                        message: "session actor exited before queued turn started".into(),
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_finalize_once_during_rewind() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, mut rx, _events) = bg_actor(&dir).await;
        let tasks = actor.turn_ctx.bridge.tasks.clone();
        let id = tasks.register_reserved_full(
            tasks.reserve_capacity().unwrap(),
            "service".into(),
            0,
            Default::default(),
            None,
            None,
            None,
            tools::TaskRegistration::background(true),
        );
        let ticket = bg_ticket(&mut actor, &key);
        let CommitAnswer::Committed(frozen) = actor.commit_background_turn(ticket) else {
            panic!()
        };
        let rewind = actor.turn_ctx.rewind.clone();
        rewind.begin_prompt(1);
        let hold = rewind.hold_persistence().await;
        std::fs::create_dir_all(rewind.points_path()).unwrap();
        let (tx, mut receipt) = oneshot::channel();
        actor
            .turn_ctx
            .events
            .downgrade()
            .subscribe_report(&key.prompt_id, tx);
        actor.running.as_ref().unwrap().worker_abort.abort();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while rewind.open_taints().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
            .unwrap();
        let (reply, _queued) = oneshot::channel();
        actor.enqueue_prompt("t2".into(), bg_prompt(), reply, None);
        assert_eq!(actor.running.as_ref().unwrap().key, key);
        assert!(actor.finished_rx.try_recv().is_err());
        assert!(receipt.try_recv().is_err());
        assert!(rx.try_recv().is_err());
        drop(hold);
        let finished = actor.finished_rx.recv().await.unwrap();
        assert_eq!(finished.key, key);
        assert!(finished.worker_error.is_some());
        assert!(finished.checkpoint_error.is_some());
        actor.handle_turn_finished(finished).await;
        let TurnOutcome::Error { message } = rx.await.unwrap() else {
            panic!()
        };
        assert!(
            message.starts_with("turn task exited")
                && message.contains("failed to persist rewind checkpoint")
        );
        let report = receipt.try_recv().unwrap().unwrap();
        assert!(Arc::ptr_eq(&report, frozen.report.as_ref().unwrap()));
        assert_eq!(report.detached_running[0].task_id, id);
        assert!(report.detached_finished.is_empty());
        close_bg_actor(actor).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_commit_races_steer_hard_stop_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        let ticket = bg_ticket(&mut actor, &key);
        let (reply, _queued) = oneshot::channel();
        actor.enqueue_prompt("steer".into(), bg_prompt(), reply, Some(key.clone()));
        assert!(matches!(
            actor.commit_background_turn(ticket),
            CommitAnswer::Retry
        ));
        let turn = BackgroundTurnState::new(key.clone());
        let check = |hard| {
            BackgroundCheck::finish(&actor.turn_ctx, turn.clone(), 1, TurnOutcome::Empty, hard)
        };
        let regular = check(None);
        let limit = check(Some(protocol::BackgroundReportReason::MaxTurns));
        let BackgroundAnswer::ContinueInput(input) = actor.check_background_turn(regular) else {
            panic!()
        };
        actor.queue_begin_edit("steer".into());
        assert!(matches!(
            actor.claim_background_input(input),
            InputClaim::Retry
        ));
        actor.queue_abort_edit(false).await;
        let BackgroundAnswer::Ready(ticket) = actor.check_background_turn(limit) else {
            panic!()
        };
        assert_eq!(actor.queued[0].inject_target.as_ref(), Some(&key));
        actor.running.as_ref().unwrap().turn_cancel.cancel();
        assert!(matches!(
            actor.commit_background_turn(ticket),
            CommitAnswer::Interrupted
        ));
        assert!(actor.running.as_ref().unwrap().frozen.is_none());
        close_bg_actor(actor).await;
    }

    #[derive(Default)]
    struct RaceInbox {
        probe: Mutex<InboxProbe>,
        visits: std::sync::atomic::AtomicUsize,
        change_every_visit: bool,
        before_recheck: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    #[async_trait::async_trait]
    impl AgentInboxDrainer for RaceInbox {
        fn runtime_generation(&self) -> u64 {
            self.probe.lock().unwrap().generation
        }
        fn with_turn_input(&self, _: &str, visit: &mut dyn FnMut(InboxProbe)) -> bool {
            if self.visits.fetch_add(1, Ordering::SeqCst) == 1 {
                if let Some(hook) = self.before_recheck.lock().unwrap().take() {
                    hook();
                }
            }
            let mut probe = self.probe.lock().unwrap();
            if self.change_every_visit {
                assert!(
                    self.visits.load(Ordering::SeqCst) <= 3,
                    "unbounded exit retries"
                );
                probe.version += 1;
            }
            visit(probe.clone());
            true
        }
        async fn drain_ready(&self, _: bool, _: bool, _: &str) -> Result<usize, String> {
            panic!("a probe must not drain")
        }
        fn on_sampling_submitted(&self, _: &[String]) {}
        fn on_turn_finished_and_claim_next(
            &self,
            _: &str,
            _: &TurnOutcome,
            _: bool,
            _: bool,
        ) -> Option<super::super::NextAgentTurn> {
            None
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_quarantine_warns_without_exposing_unverified_details() {
        let dir = tempfile::tempdir().unwrap();
        let (actor, _, _rx, mut events) = bg_actor(&dir).await;
        let record = super::super::tasks::tests::dummy_snapshot(
            "unverified-secret",
            tools::TerminationReason::Unknown,
        );
        let registry = tools::TaskRegistry::new();
        registry.set_owner_session_id("test");
        actor
            .turn_ctx
            .tasks_coordinator
            .lock()
            .unwrap()
            .restore_from_history(&[record], &[], &registry);
        notify_quarantined_tasks(&actor.turn_ctx);
        let notice = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(event) = events.recv().await {
                if let SessionEvent::Notice { text } = event {
                    if text.contains("quarantined") {
                        return text;
                    }
                }
            }
            panic!("missing quarantine diagnostic")
        })
        .await
        .unwrap();
        assert!(notice.contains("quarantined 1 background task ") && notice.contains("/tasks"));
        assert!(!notice.contains("unverified-secret"));
        assert_eq!(registry.undelivered_count(), 1);
        close_bg_actor(actor).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_exit_bounds_continuous_inbox_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, _, _rx, _events) = bg_actor(&dir).await;
        let inbox = Arc::new(RaceInbox {
            change_every_visit: true,
            ..Default::default()
        });
        inbox.probe.lock().unwrap().owner = "/root/worker".into();
        actor.turn_ctx.inbox_drainer = Some(inbox.clone());
        let tasks = &actor.turn_ctx.bridge.tasks;
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "test".into(),
            0,
            Default::default(),
            None,
        );
        let run = actor.running.as_mut().unwrap();
        run.turn_cancel.cancel();
        let frozen = SessionActor::freeze_worker_exit(&actor.turn_ctx, run, TurnOutcome::Cancelled);
        assert_eq!(frozen.candidate, TurnOutcome::Cancelled);
        assert!(run.injection_closed && !run.admission_open);
        let report = frozen.report.as_ref().unwrap();
        assert_eq!(report.owner_agent_path, "/root/worker");
        assert_eq!(report.unresolved[0].task_id, id);
        tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(1), false, false, None)
            .unwrap();
        assert!(Arc::ptr_eq(
            &frozen,
            &SessionActor::freeze_worker_exit(&actor.turn_ctx, run, TurnOutcome::Empty)
        ));
        assert_eq!(inbox.visits.load(Ordering::SeqCst), 3);
        close_bg_actor(actor).await;
    }

    // Stop immediately before acquiring the inbox lock for the second time.
    // The competing thread can commit an exit even with task events stalled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_abnormal_exit_rechecks_inbox_and_terminal() {
        for (steer, exit) in [(true, false), (false, true), (true, true)] {
            race_worker_exit(steer, exit).await;
        }
    }

    async fn race_worker_exit(steer: bool, exit: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, reply, _events) = bg_actor(&dir).await;
        let tasks = actor.turn_ctx.bridge.tasks.clone();
        let id = tasks.register_reserved_full(
            tasks.reserve_capacity().unwrap(),
            "service".into(),
            0,
            Default::default(),
            None,
            None,
            None,
            tools::TaskRegistration::background(true),
        );
        let inbox = Arc::new(RaceInbox::default());
        inbox.probe.lock().unwrap().owner = "/root/worker".into();
        actor.turn_ctx.inbox_drainer = Some(inbox.clone());
        let (entered, ready) = std::sync::mpsc::channel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let release = barrier.clone();
        *inbox.before_recheck.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            release.wait();
        }));
        let competing = inbox.clone();
        let thread = std::thread::spawn(move || {
            if ready
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_err()
            {
                return false;
            }
            if steer {
                let mut probe = competing.probe.lock().unwrap();
                probe.version += 1;
                probe.steer = true;
            }
            let completed = !exit
                || tasks
                    .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
                    .is_some();
            barrier.wait();
            completed
        });
        let (tx, report) = oneshot::channel();
        actor
            .turn_ctx
            .events
            .downgrade()
            .subscribe_report(&key.prompt_id, tx);
        actor.running.as_ref().unwrap().turn_cancel.cancel();
        let error = TurnOutcome::Error {
            message: "worker panic".into(),
        };
        stop_bg_worker(&mut actor).await;
        actor
            .handle_turn_finished(TurnFinished {
                key,
                outcome: error.clone(),
                worker_error: Some("worker panic".into()),
                checkpoint_error: None,
            })
            .await;
        drop(inbox.before_recheck.lock().unwrap().take());
        assert!(thread.join().unwrap(), "exit skipped inbox revalidation");
        assert_eq!(reply.await.unwrap(), error);
        let report = report.await.unwrap().unwrap();
        assert_eq!(report.owner_agent_path, "/root/worker");
        assert!(
            inbox.visits.load(Ordering::SeqCst) >= 3,
            "conflict must trigger revalidation"
        );
        if exit {
            assert_eq!(report.detached_finished[0].exit_code, Some(7));
            assert!(report.detached_running.is_empty());
        } else {
            assert_eq!(report.detached_running.len(), 1);
            assert!(report.detached_finished.is_empty());
        }
        assert_eq!(inbox.probe.lock().unwrap().steer, steer);
        close_bg_actor(actor).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_commit_races_barrier_matrix() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Point {
            AfterProbe,
            BeforeCommit,
            AfterCommit,
        }
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Change {
            User,
            Agent,
            Queue,
            Passive,
            Exit,
            Cancel,
            Stale,
        }
        use Change::*;
        use Point::*;
        for point in [AfterProbe, BeforeCommit, AfterCommit] {
            for change in [User, Agent, Queue, Passive, Exit, Cancel, Stale] {
                let dir = tempfile::tempdir().unwrap();
                let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
                let inbox = Arc::new(RaceInbox::default());
                actor.turn_ctx.inbox_drainer = Some(inbox.clone());
                let tasks = actor.turn_ctx.bridge.tasks.clone();
                let id = tasks.register_reserved_full(
                    tasks.reserve_capacity().unwrap(),
                    "service".into(),
                    0,
                    Default::default(),
                    None,
                    None,
                    None,
                    tools::TaskRegistration::background(true),
                );
                let cancel = actor.running.as_ref().unwrap().turn_cancel.clone();
                let barrier = Arc::new(tokio::sync::Barrier::new(2));
                let gate = barrier.clone();
                let remote = inbox.clone();
                let target = key.clone();
                let writer = tokio::spawn(async move {
                    gate.wait().await;
                    let mut command = None;
                    match change {
                        Agent | Passive => {
                            let mut p = remote.probe.lock().unwrap();
                            p.version += 1;
                            p.steer = change == Agent;
                        }
                        Exit => {
                            tasks
                                .commit_terminal(
                                    &id,
                                    tools::TerminationReason::Exited(7),
                                    false,
                                    false,
                                    None,
                                )
                                .unwrap();
                        }
                        Cancel => cancel.cancel(),
                        Queue | User => {
                            let (respond_to, rx) = oneshot::channel();
                            let route = if change == Queue {
                                FollowUpRoute::Queue
                            } else {
                                FollowUpRoute::SteerCurrent {
                                    expected_target: target,
                                }
                            };
                            command = Some((
                                PromptRequest {
                                    prompt_id: "other".into(),
                                    text: "accepted".into(),
                                    image_spans: vec![],
                                    route,
                                    respond_to,
                                    accepted_to: None,
                                    client_submission: None,
                                    start_if_idle: true,
                                },
                                rx,
                            ));
                        }
                        Stale => {}
                    }
                    command
                });
                let state = BackgroundTurnState::new(key.clone());
                let before = state.clone();
                assert_eq!(actor.probe_turn_input(&key).state, InputState::Empty);
                let mut ticket = (point != AfterProbe).then(|| bg_ticket(&mut actor, &key));
                let mut commits = 0;
                if point == AfterCommit {
                    assert!(matches!(
                        actor.commit_background_turn(ticket.take().unwrap()),
                        CommitAnswer::Committed(_)
                    ));
                    commits += 1;
                }
                barrier.wait().await;
                let mut pending = None;
                if let Some((cmd, rx)) = writer.await.unwrap() {
                    actor.handle_prompt(cmd).await;
                    pending = Some(rx);
                }
                if change == Stale {
                    let stale = TurnKey {
                        prompt_id: key.prompt_id.clone(),
                        generation: key.generation - 1,
                    };
                    actor
                        .handle_turn_finished(TurnFinished {
                            key: stale,
                            outcome: TurnOutcome::Empty,
                            worker_error: None,
                            checkpoint_error: None,
                        })
                        .await;
                }
                if let Some(ticket) = ticket {
                    match (change, actor.commit_background_turn(ticket)) {
                        (Cancel, CommitAnswer::Interrupted) => {}
                        (Stale, CommitAnswer::Committed(_)) => commits += 1,
                        (Agent | Passive | User | Queue | Exit, CommitAnswer::Retry) => {}
                        _ => panic!("unexpected decision for {change:?} at {point:?}"),
                    }
                }
                if commits == 0 {
                    let check = BackgroundCheck::finish(
                        &actor.turn_ctx,
                        state.clone(),
                        1,
                        TurnOutcome::Empty,
                        None,
                    );
                    match (change, actor.check_background_turn(check)) {
                        (Cancel, BackgroundAnswer::Interrupted) => {}
                        (Agent | User, BackgroundAnswer::ContinueInput(_)) => {}
                        (Queue | Passive | Exit | Stale, BackgroundAnswer::Ready(ticket)) => {
                            assert!(matches!(
                                actor.commit_background_turn(ticket),
                                CommitAnswer::Committed(_)
                            ));
                            commits += 1;
                        }
                        _ => panic!("unexpected recheck for {change:?} at {point:?}"),
                    }
                }
                let run = actor.running.as_ref().unwrap();
                assert_eq!(run.key, key);
                assert_eq!(state, before);
                assert_eq!(
                    commits,
                    usize::from(point == AfterCommit || !matches!(change, Cancel | Agent | User))
                );
                assert_eq!(run.injection_closed, commits == 1);
                if let Some(frozen) = &run.frozen {
                    let report = frozen.report.as_ref().unwrap();
                    if change == Exit && point != AfterCommit {
                        assert_eq!(report.detached_finished[0].exit_code, Some(7));
                    } else {
                        assert_eq!(report.detached_running.len(), 1);
                    }
                }
                if let Some(mut rx) = pending {
                    assert_eq!(actor.queued.len(), 1, "{point:?} {change:?}");
                    assert_eq!(
                        actor.queued[0].inject_target.is_some(),
                        change == User && point != AfterCommit
                    );
                    assert!(matches!(
                        rx.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ));
                }
                assert_eq!(inbox.probe.lock().unwrap().steer, change == Agent);
                close_bg_actor(actor).await;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_commit_races_inbox_versions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        let inbox = Arc::new(RaceInbox::default());
        actor.turn_ctx.inbox_drainer = Some(inbox.clone());
        let mut turn = BackgroundTurnState::new(key.clone());
        let before = turn.clone();
        let passive = bg_ticket(&mut actor, &key);
        inbox.probe.lock().unwrap().version += 1;
        assert!(matches!(
            actor.commit_background_turn(passive),
            CommitAnswer::Retry
        ));
        let active = bg_ticket(&mut actor, &key);
        {
            let mut probe = inbox.probe.lock().unwrap();
            probe.steer = true;
            probe.version += 1;
        }
        assert!(matches!(
            actor.commit_background_turn(active),
            CommitAnswer::Retry
        ));
        let request =
            BackgroundCheck::finish(&actor.turn_ctx, turn.clone(), 1, TurnOutcome::Empty, None);
        let BackgroundAnswer::ContinueInput(input) = actor.check_background_turn(request) else {
            panic!()
        };
        inbox.probe.lock().unwrap().version += 1;
        assert!(matches!(
            actor.claim_background_input(input),
            InputClaim::Retry
        ));
        assert_eq!(turn, before);
        inbox.probe.lock().unwrap().steer = false;
        let stale =
            BackgroundCheck::finish(&actor.turn_ctx, turn.clone(), 1, TurnOutcome::Empty, None);
        inbox.probe.lock().unwrap().generation += 1;
        assert!(matches!(
            actor.check_background_turn(stale),
            BackgroundAnswer::Interrupted
        ));
        turn.veto(1);
        let missing = BackgroundCheck::finish(&actor.turn_ctx, turn, 2, TurnOutcome::Empty, None);
        let BackgroundAnswer::Ready(ticket) = actor.check_background_turn(missing) else {
            panic!()
        };
        let CommitAnswer::Committed(frozen) = actor.commit_background_turn(ticket) else {
            panic!()
        };
        inbox.probe.lock().unwrap().steer = true;
        assert_eq!(
            frozen.report.as_ref().unwrap().reason,
            Some(protocol::BackgroundReportReason::MissingReport)
        );
        assert!(matches!(frozen.candidate, TurnOutcome::Error { .. }));
        assert!(!actor.admit_steer_target(&key));
        close_bg_actor(actor).await;
    }

    fn bg_prompt() -> TurnRequest {
        TurnRequest::Prompt {
            text: "test".into(),
            image_spans: vec![],
            mention_source: MentionSource::Prompt,
        }
    }

    async fn bg_actor(
        dir: &tempfile::TempDir,
    ) -> (
        SessionActor,
        TurnKey,
        oneshot::Receiver<TurnOutcome>,
        super::super::SessionEventReceiver,
    ) {
        let cwd = dir.path().to_owned();
        let (mut actor, _, _, _, events) = tokio::task::spawn_blocking(move || {
            build_actor_for_test(
                cwd.join("test.jsonl"),
                cwd,
                vec![],
                "test",
                Default::default(),
                Default::default(),
                Default::default(),
                vec![],
            )
        })
        .await
        .unwrap();
        actor.turn_ctx.background_task_auto_wake = false;
        actor.turn_ctx.finish_policy = tools::FinishPolicy::HeadlessBlock;
        actor.next_turn_generation = 2; // Leave a prior generation for stale receipts.
        let (reply, rx) = oneshot::channel();
        assert!(actor.start_turn("t1".into(), bg_prompt(), reply).await);
        let key = actor.running.as_ref().unwrap().key.clone();
        (actor, key, rx, events)
    }

    // A synthetic TurnFinished can discard the real supervisor's join handle
    // while it is still publishing the rewind checkpoint.
    async fn stop_bg_worker(actor: &mut SessionActor) {
        if let Some(run) = actor.running.as_mut() {
            run.worker_abort.abort();
            if !run.supervisor_join.is_finished() {
                (&mut run.supervisor_join).await.unwrap();
            }
        }
    }

    pub(super) async fn close_bg_actor(mut actor: SessionActor) {
        stop_bg_worker(&mut actor).await;
        let chat = actor.turn_ctx.chat.clone();
        drop(actor);
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_input_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        let (reply, _queued) = oneshot::channel();
        actor.enqueue_prompt_with_opts(
            "steer".into(),
            bg_prompt(),
            reply,
            Some(key.clone()),
            true,
            Default::default(),
        );
        let state = |a: &SessionActor| {
            (
                a.next_lease_id,
                a.active_leases.len(),
                a.queued.len(),
                a.queued[0].strict_steer,
                a.queued[0].inject_target.clone(),
                a.running.as_ref().unwrap().injection_closed,
            )
        };
        // Stop the fixture worker before taking an exact history baseline.
        actor.running.as_ref().unwrap().worker_abort.abort();
        let _ = actor.finished_rx.recv().await.unwrap();
        let chat = actor.turn_ctx.chat.clone();
        chat.push_item(protocol::ConversationItem::system_reminder(
            "probe sentinel",
        ))
        .await
        .unwrap();
        let history =
            serde_json::to_value(chat.items().await.unwrap().iter().collect::<Vec<_>>()).unwrap();
        let persisted = tokio::fs::read(chat.path()).await.unwrap();
        let mut repeated = super::super::stationarity::IdenticalToolCallRun::default();
        for _ in 0..8 {
            repeated.observe("same", "bash", false);
        }
        assert!(repeated.take_nudge());
        let before = state(&actor);
        let probe = actor.probe_turn_input(&key);
        assert_eq!(probe.state, InputState::Ready);
        assert_eq!(actor.probe_turn_input(&key), probe);
        assert_eq!(state(&actor), before);
        // Drive the actual worker claim with a ticket invalidated by an edit.
        // Retry must leave both the previous signature and its nudge intact.
        let mut ctx = actor.turn_ctx.clone();
        let (tx, mut commands) = mpsc::unbounded_channel();
        ctx.cmd_tx = tx;
        let cancel = CancellationToken::new();
        let request = BackgroundCheck::finish(
            &ctx,
            BackgroundTurnState::new(key.clone()),
            1,
            TurnOutcome::Empty,
            None,
        );
        let worker = async {
            let BackgroundAnswer::ContinueInput(input) =
                ctx.check_background_turn(request, &cancel).await
            else {
                panic!("expected steer")
            };
            super::super::turn::continue_background_input(
                &ctx,
                input,
                &cancel,
                &mut repeated,
                &mut crate::subagents::ModelDirectives::default(),
            )
            .await
        };
        let control = async {
            let Some(SessionCommand::CheckBackgroundTurn {
                request,
                respond_to,
            }) = commands.recv().await
            else {
                panic!("missing check")
            };
            assert!(respond_to
                .send(actor.check_background_turn(*request))
                .is_ok());
            actor.queue_begin_edit("steer".into());
            assert_eq!(actor.probe_turn_input(&key).state, InputState::Editing);
            let Some(SessionCommand::ClaimBackgroundInput { input, respond_to }) =
                commands.recv().await
            else {
                panic!("missing claim")
            };
            assert!(respond_to.send(actor.claim_background_input(input)).is_ok());
        };
        let (retry, ()) = tokio::join!(worker, control);
        assert!(retry.unwrap().is_none());
        assert_eq!(state(&actor), before);
        assert_eq!(
            history,
            serde_json::to_value(chat.items().await.unwrap().iter().collect::<Vec<_>>()).unwrap()
        );
        assert_eq!(persisted, tokio::fs::read(chat.path()).await.unwrap());
        assert_eq!(repeated.run_len, 8);
        assert_eq!(repeated.observe("same", "bash", false), 9);
        assert!(!repeated.take_nudge());
        actor.queue_abort_edit(false).await;
        assert_ne!(actor.probe_turn_input(&key).version, probe.version);
        let request = BackgroundCheck::finish(
            &actor.turn_ctx,
            BackgroundTurnState::new(key.clone()),
            1,
            TurnOutcome::Empty,
            None,
        );
        let BackgroundAnswer::ContinueInput(input) = actor.check_background_turn(request) else {
            panic!()
        };
        let budget = protocol::ContentBudget::new(32, 65536);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 0,
                retained_growth: 0,
            }
        })
        .unwrap();
        let original = actor.turn_ctx.events.clone();
        let (sender, _events) = super::super::session_event_channel();
        actor.turn_ctx.events = sender.with_policy(
            super::super::EventDeliveryPolicy::ReliablePrepared(budget.clone(), admission),
        );
        let baseline = budget.snapshot();
        let _hold = budget
            .try_reserve(0, baseline.max_bytes - baseline.bytes)
            .unwrap();
        let usage = budget.snapshot();
        assert_eq!(actor.probe_turn_input(&key), input.local);
        assert!(matches!(
            actor.claim_background_input(input),
            InputClaim::BudgetDenied
        ));
        assert_eq!(usage, budget.snapshot());
        assert_eq!(state(&actor), before);
        actor.turn_ctx.events = original;
        let (tx, rx) = oneshot::channel();
        actor.lease_pending_steers(key.clone(), tx, true, false);
        let _lease = rx.await.unwrap();
        assert_eq!(actor.probe_turn_input(&key).state, InputState::Leased);
        close_bg_actor(actor).await;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CleanupOrder {
        WithinBudget,
        BeforeRecheck,
        BeforeCommit,
        RetryStillPending,
        StillPending,
        AfterCommit,
    }

    // Intercept only the worker's mailbox traffic. In particular the second
    // CheckBackgroundTurn is a real request made after wait_cleanup returns.
    async fn cleanup_order(order: CleanupOrder) {
        use tokio::time::{self, Duration, Instant};
        use tools::{TerminationReason::Exited, SHUTDOWN_BUDGET};

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_owned();
        let answer = |text| {
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(text, vec![]),
            }])
        };
        // The synchronous actor fixture uses block_in_place for chat startup.
        let (mut actor, tx, _, probe, _events) = tokio::task::spawn_blocking(move || {
            build_actor_for_test(
                cwd.join("test.jsonl"),
                cwd,
                vec![],
                "test",
                Default::default(),
                Default::default(),
                Default::default(),
                vec![answer("premature"), answer("verified exit 7")],
            )
        })
        .await
        .unwrap();
        actor.turn_ctx.background_task_auto_wake = false;
        actor.turn_ctx.finish_policy = tools::FinishPolicy::HeadlessBlock;
        let tasks = actor.turn_ctx.bridge.tasks.clone();
        let owner = actor.turn_ctx.executor_session_id.clone();
        tasks.set_owner_session_id(owner.clone());
        let (sink, events) = tools::TaskEventSink::channel();
        tasks.set_event_sink(sink);
        actor.task_event_rx = events;
        let (proxy, mut commands) = mpsc::unbounded_channel();
        actor.turn_ctx.cmd_tx = proxy;
        let runner = tokio::spawn(actor.run());
        let (reply, mut result) = oneshot::channel();
        tx.send(SessionCommand::Prompt {
            prompt_id: "cleanup".into(),
            text: "verify".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to: reply,
            accepted_to: None,
            client_submission: None,
        })
        .unwrap();

        let publish = |id: &str| {
            let record = tasks
                .commit_terminal(id, Exited(7), false, false, None)
                .unwrap();
            assert_eq!(record.termination, Some(Exited(7)));
            assert!(!record.cleanup_unconfirmed && record.delivery.is_none());
        };
        let mut checks = 0;
        let mut id = String::new();
        let mut deadline = None;
        let mut frozen = None;
        let mut retried = false;
        let invalidate_ticket = matches!(
            order,
            CleanupOrder::BeforeCommit | CleanupOrder::RetryStillPending
        );
        let settled_at_recheck = matches!(
            order,
            CleanupOrder::WithinBudget | CleanupOrder::BeforeRecheck
        );
        let outcome = loop {
            let command = tokio::select! {
                reply = &mut result => break reply.unwrap(),
                cmd = commands.recv() => cmd.unwrap(),
                _ = time::sleep(Duration::from_secs(10)) => panic!("stuck at check {checks} for {order:?}"),
            };
            match command {
                SessionCommand::CheckBackgroundTurn {
                    request,
                    respond_to,
                } if !request.batch => {
                    checks += 1;
                    assert_eq!(request.turn.key.prompt_id, "cleanup");
                    if checks == 1 {
                        assert!(!request.cleanup_expired);
                        id = tasks.register_reserved(
                            tasks.reserve_capacity().unwrap(),
                            "fixture".into(),
                            1,
                            Default::default(),
                            None,
                        );
                        assert!(tasks.transition_to_draining(&id, Exited(7)));
                        tasks.mark_cleanup_unconfirmed(&id);
                        time::pause();
                        deadline = Some(Instant::now() + SHUTDOWN_BUDGET);
                    } else if checks == 2 {
                        let limit = deadline.unwrap();
                        assert_eq!(request.cleanup_expired, order != CleanupOrder::WithinBudget);
                        assert_eq!(Instant::now() >= limit, request.cleanup_expired);
                        // Tokio timers round up to the next millisecond.
                        assert!(Instant::now() <= limit + Duration::from_millis(1));
                        if order == CleanupOrder::BeforeRecheck {
                            // The deadline has fired. The actor has not received
                            // the check yet, so publication must win this race.
                            time::advance(Duration::from_millis(1)).await;
                            publish(&id);
                        }
                        let record = tasks.record_snapshot(&id).unwrap();
                        assert_eq!(record.cleanup_unconfirmed, !settled_at_recheck);
                        assert!(record.delivery.is_none());
                    } else if invalidate_ticket && checks == 3 {
                        // Only the optimistic commit backoff may have elapsed.
                        assert!(retried && request.cleanup_expired);
                        assert!(Instant::now() <= deadline.unwrap() + Duration::from_millis(5));
                        assert_eq!(probe.captured_requests().len(), 1);
                        assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
                    } else {
                        assert!(
                            (settled_at_recheck && checks == 3)
                                || (order == CleanupOrder::BeforeCommit && checks == 4),
                            "unexpected retry for {order:?}"
                        );
                    }
                    let (ack, receipt) = oneshot::channel();
                    tx.send(SessionCommand::CheckBackgroundTurn {
                        request,
                        respond_to: ack,
                    })
                    .unwrap();
                    let answer = receipt.await.unwrap();
                    if checks == 1 {
                        assert!(matches!(&answer, BackgroundAnswer::ContinueWithEvidence(e)
                            if e.cut.pending_cleanup() == Some(id.as_str())));
                    } else if checks == 2 {
                        if settled_at_recheck {
                            assert!(matches!(&answer, BackgroundAnswer::ContinueWithEvidence(e)
                                if e.cut.pending_cleanup().is_none() && e.cut.actions.contains_key(&id)));
                        } else {
                            let BackgroundAnswer::Ready(ticket) = &answer else {
                                panic!("expired cleanup must not start another wait or sample");
                            };
                            assert!(
                                matches!(&ticket.frozen.candidate, TurnOutcome::Error { message }
                                if message.contains("Unverified") && message.contains("cleanup unconfirmed") && message.contains(&id))
                            );
                        }
                        if !invalidate_ticket {
                            time::resume();
                        }
                    } else if invalidate_ticket && checks == 3 {
                        if order == CleanupOrder::BeforeCommit {
                            let BackgroundAnswer::ContinueWithEvidence(e) = &answer else {
                                panic!("settlement without observation must not authorize the old answer");
                            };
                            assert!(e.cut.pending_cleanup().is_none());
                            assert!(e.cut.actions.contains_key(&id));
                            assert_eq!(e.cut.report.unresolved[0].exit_code, Some(7));
                        } else {
                            assert!(matches!(&answer, BackgroundAnswer::Ready(t)
                                if matches!(&t.frozen.candidate, TurnOutcome::Error { message }
                                    if message.contains("Unverified") && message.contains(&id))));
                        }
                        time::resume();
                    }
                    assert!(respond_to.send(answer).is_ok());
                    if checks == 1 && order == CleanupOrder::WithinBudget {
                        time::sleep(SHUTDOWN_BUDGET / 2).await;
                        publish(&id);
                    }
                }
                SessionCommand::CommitBackgroundTurn { ticket, respond_to } => {
                    let invalidate = invalidate_ticket && checks == 2;
                    if invalidate {
                        assert!(!retried && frozen.is_none());
                        assert!(
                            matches!(&ticket.frozen.candidate, TurnOutcome::Error { message }
                            if message.contains("Unverified") && message.contains(&id))
                        );
                        assert!(
                            ticket.frozen.report.as_ref().unwrap().unresolved[0]
                                .cleanup_unconfirmed
                        );
                        // The failure ticket is ready but has not reached freeze_at_revision.
                        if order == CleanupOrder::BeforeCommit {
                            publish(&id);
                        } else {
                            // A newer unconfirmed cleanup report also changes
                            // the revision but cannot grant a fresh budget.
                            tasks.mark_cleanup_unconfirmed(&id);
                        }
                    }
                    let (ack, receipt) = oneshot::channel();
                    tx.send(SessionCommand::CommitBackgroundTurn {
                        ticket,
                        respond_to: ack,
                    })
                    .unwrap();
                    let answer = receipt.await.unwrap();
                    if invalidate {
                        assert!(matches!(answer, CommitAnswer::Retry));
                        retried = true;
                    }
                    if let CommitAnswer::Committed(decision) = &answer {
                        assert!(frozen.replace(decision.clone()).is_none());
                        if order == CleanupOrder::AfterCommit {
                            // Delay delivery of the committed decision to the
                            // worker until the live task is fully settled.
                            publish(&id);
                        }
                    }
                    assert!(respond_to.send(answer).is_ok());
                }
                other => tx.send(other).unwrap(),
            }
        };
        let frozen = frozen.unwrap();
        assert_eq!(retried, invalidate_ticket);
        assert_eq!(frozen.candidate, outcome);
        let record = tasks.record_snapshot(&id).unwrap();
        assert_eq!(record.owner_session_id.as_ref(), Some(&owner));
        assert_eq!(tasks.stop_reason(&id), None);
        if settled_at_recheck || order == CleanupOrder::BeforeCommit {
            assert_eq!(checks, 3 + usize::from(retried));
            let requests = probe.captured_requests();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].items.iter().any(|item| matches!(item,
                protocol::ConversationItem::BackgroundTaskNotice(n)
                if n.entries.iter().any(|e| e.task_id == id && e.exit_code == Some(7))
            )));
            assert!(
                matches!(outcome, TurnOutcome::Completed { final_text } if final_text == "verified exit 7")
            );
            let delivered = record.delivery.unwrap();
            assert_eq!(delivered.task_id, id);
            assert_eq!(delivered.owner_session_id.as_ref(), Some(&owner));
            assert!(matches!(
                delivered.kind,
                tools::DeliverySource::Notice { .. }
            ));
        } else {
            assert_eq!(probe.captured_requests().len(), 1);
            assert_eq!(checks, 2 + usize::from(retried));
            assert!(record.delivery.is_none());
            let report = frozen.report.as_ref().unwrap();
            assert_eq!(
                report.reason,
                Some(protocol::BackgroundReportReason::DeliveryError)
            );
            assert_eq!(report.unresolved.len(), 1);
            assert_eq!(report.unresolved[0].task_id, id);
            assert!(report.unresolved[0].cleanup_unconfirmed);
        }
        if matches!(
            order,
            CleanupOrder::StillPending | CleanupOrder::RetryStillPending
        ) {
            assert!(record.cleanup_unconfirmed);
            publish(&id);
        } else {
            assert_eq!(record.termination, Some(Exited(7)));
            assert!(!record.cleanup_unconfirmed);
        }
        let (shutdown, done) = oneshot::channel();
        tx.send(SessionCommand::ConfirmShutdown {
            respond_to: shutdown,
        })
        .unwrap();
        done.await.unwrap().unwrap();
        runner.await.unwrap();
    }

    #[tokio::test]
    async fn bg_p0_cleanup_within_budget() {
        cleanup_order(CleanupOrder::WithinBudget).await;
    }

    #[tokio::test]
    async fn bg_p0_cleanup_after_timeout_before_recheck() {
        cleanup_order(CleanupOrder::BeforeRecheck).await;
    }

    #[tokio::test]
    async fn bg_p0_cleanup_after_failure_candidate_before_commit() {
        cleanup_order(CleanupOrder::BeforeCommit).await;
        cleanup_order(CleanupOrder::RetryStillPending).await;
    }

    #[tokio::test]
    async fn bg_p0_cleanup_pending_at_recheck() {
        cleanup_order(CleanupOrder::StillPending).await;
    }

    #[tokio::test]
    async fn bg_p0_cleanup_after_failure_commit() {
        cleanup_order(CleanupOrder::AfterCommit).await;
    }

    struct ServiceTree {
        dir: Arc<tools::TaskDirectory>,
        child: tools::OwnerKey,
    }
    impl tools::TaskSupervisor for ServiceTree {
        fn child_tasks(&self, _: &str) -> Option<Arc<tools::TaskRegistry>> {
            None
        }
        fn service_context(&self, _: &str) -> Option<(Arc<tools::TaskDirectory>, tools::OwnerKey)> {
            Some((self.dir.clone(), self.child.clone()))
        }
    }

    fn running_job(tasks: &tools::TaskRegistry, key: &TurnKey) -> String {
        tasks.register_reserved(
            tasks
                .reserve_capacity()
                .unwrap()
                .with_origin(tools::TaskOriginRef {
                    origin_session_id: tasks.owner_session_id().unwrap(),
                    origin_agent_path: "/root/worker".into(),
                    started_turn_id: key.prompt_id.clone(),
                    generation: key.generation,
                }),
            "background".into(),
            0,
            Default::default(),
            None,
        )
    }

    #[tokio::test]
    async fn bg_p1_root_retention_rechecks_before_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        actor.turn_ctx.finish_policy = tools::FinishPolicy::InteractiveRoot;
        let tasks = actor.turn_ctx.bridge.tasks.clone();
        tasks.set_owner_session_id(actor.turn_ctx.executor_session_id.clone());
        let (sink, rx) = tools::TaskEventSink::channel();
        tasks.set_event_sink(sink);
        actor.task_event_rx = rx;
        let id = running_job(&tasks, &key);
        let check = |actor: &mut SessionActor, ids: Vec<String>| {
            let mut state = BackgroundTurnState::new(key.clone());
            state.offered = ids.clone();
            let candidate = TurnOutcome::Completed {
                final_text: serde_json::json!({"answer":"pending","retain_task_ids":ids})
                    .to_string(),
            };
            let request = BackgroundCheck::finish(&actor.turn_ctx, state, 1, candidate, None);
            actor.check_background_turn(request)
        };
        let BackgroundAnswer::Ready(first) = check(&mut actor, vec![id.clone()]) else {
            panic!("first")
        };
        let other = running_job(&tasks, &key);
        assert!(matches!(
            actor.commit_background_turn(first),
            CommitAnswer::Retry
        ));
        assert!(!tasks.is_retained(&id));
        assert!(matches!(
            check(&mut actor, vec![id.clone()]),
            BackgroundAnswer::ContinueWithEvidence(_)
        ));
        let mut both = vec![id.clone(), other.clone()];
        both.sort();
        let BackgroundAnswer::Ready(second) = check(&mut actor, both.clone()) else {
            panic!("second")
        };
        tasks
            .commit_terminal(
                &other,
                tools::TerminationReason::Exited(7),
                false,
                false,
                None,
            )
            .unwrap();
        assert!(matches!(
            actor.commit_background_turn(second),
            CommitAnswer::Retry
        ));
        assert!(matches!(
            check(&mut actor, both),
            BackgroundAnswer::ContinueWithEvidence(_)
        ));
        actor.drain_task_events();
        {
            let mut coordinator = actor.coordinator.lock().unwrap();
            let (draft, ids) = coordinator.reserve_next_batch(1, 16384).unwrap();
            assert_eq!(ids, [other]);
            coordinator.commit_batch_delivered(&ids, &draft.delivery_id, 1, None, &tasks);
        }
        let BackgroundAnswer::Ready(last) = check(&mut actor, vec![id.clone()]) else {
            panic!("last")
        };
        tasks.append_log_chunk(&id, b"progress");
        let CommitAnswer::Committed(frozen) = actor.commit_background_turn(last) else {
            panic!("log output must not invalidate retention")
        };
        let report = frozen.report.as_ref().unwrap();
        assert_eq!(report.retained_task_ids, std::slice::from_ref(&id));
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(report.unresolved[0].task_id, id);
        assert!(
            !tasks.is_retained(&id),
            "no retention before the answer is durable"
        );
        assert!(
            matches!(&frozen.candidate,TurnOutcome::Completed{final_text} if final_text=="pending")
        );
        tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
            .unwrap();
        close_bg_actor(actor).await;
    }

    type ActorTransfer = (
        Arc<tools::TaskRegistry>,
        Arc<tools::TaskRegistry>,
        Arc<tools::TaskDirectory>,
        tools::OwnerKey,
        tools::OwnerKey,
    );

    fn setup_actor_transfer(actor: &mut SessionActor, dir: &tempfile::TempDir) -> ActorTransfer {
        actor.turn_ctx.finish_policy = tools::FinishPolicy::ChildBlock;
        let child = actor.turn_ctx.bridge.tasks.clone();
        child.set_owner_session_id(actor.turn_ctx.executor_session_id.clone());
        let parent = Arc::new(tools::TaskRegistry::new());
        let from = tools::OwnerKey {
            session_id: child.owner_session_id().unwrap(),
            generation: 1,
        };
        let to = tools::OwnerKey {
            session_id: "parent".into(),
            generation: 2,
        };
        parent.set_owner_session_id(to.session_id.clone());
        if child.log_store().is_some() {
            parent.set_log_store(Arc::new(
                tools::TaskLogStore::new_persistent(
                    dir.path().join("parent.jsonl"),
                    Default::default(),
                )
                .unwrap(),
            ));
        }
        let directory = Arc::new(tools::TaskDirectory::default());
        directory.bind(from.clone(), Some(to.session_id.clone()), &child);
        directory.bind(to.clone(), None, &parent);
        child.set_supervisor(Arc::new(ServiceTree {
            dir: directory.clone(),
            child: from.clone(),
        }));
        let inbox = Arc::new(RaceInbox::default());
        inbox.probe.lock().unwrap().receiver = Some(to.clone());
        actor.turn_ctx.inbox_drainer = Some(inbox);
        (child, parent, directory, from, to)
    }

    #[tokio::test]
    async fn bg_p1_b03_expired_cleanup_transfers_peer_without_renewal() {
        use tokio::time::{self, Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, rx, _events) = bg_actor(&dir).await;
        let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
        let draining = running_job(&child, &key);
        let live = running_job(&child, &key);
        let exit = tools::TerminationReason::Exited(7);
        assert!(child.transition_to_draining(&draining, exit.clone()));
        child.mark_cleanup_unconfirmed(&draining);
        let check = |actor: &mut SessionActor| {
            let mut req = BackgroundCheck::finish(
                &actor.turn_ctx,
                BackgroundTurnState::new(key.clone()),
                1,
                TurnOutcome::Empty,
                None,
            );
            req.cleanup_expired = true;
            req.batch = true;
            req.channel = ReportChannel::Fallback;
            let BackgroundAnswer::Ready(ticket) = actor.check_background_turn(req) else {
                panic!("expected a settlement ticket")
            };
            ticket
        };
        let at = Instant::now();
        child.wait_cleanup(&draining, at).await;
        let first = check(&mut actor);
        first.transfer.as_ref().unwrap().prepare().await.unwrap();
        assert!(matches!(
            actor.commit_background_turn(first),
            CommitAnswer::Transferred(None)
        ));
        let last = check(&mut actor);
        let CommitAnswer::Committed(frozen) = actor.commit_background_turn(last) else {
            panic!("must fail the unsettled item")
        };
        let report = frozen.report.as_ref().unwrap();
        assert_eq!(
            report.reason,
            Some(protocol::BackgroundReportReason::DeliveryError)
        );
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(report.unresolved[0].task_id, draining);
        assert_eq!(report.handoffs[0].task.task_id, live);
        stop_bg_worker(&mut actor).await;
        // Poll the cleanup boundary itself. The asynchronous history write
        // after it can otherwise advance Tokio's paused clock to the live
        // peer's 120s stall timer while the file worker finishes.
        time::pause();
        assert_eq!(
            child.settlement_deadline(std::iter::once(draining.as_str())),
            Some(at)
        );
        let cleanup = tokio::select! {
            biased;
            result = child.cleanup_owner(&from.session_id,tools::SHUTDOWN_BUDGET)=> result,
            _ = std::future::ready(()) => panic!("expired cleanup was pending on first poll"),
        };
        assert!(cleanup.timed_out);
        assert_eq!(
            cleanup.cleanup_unconfirmed_task_ids,
            std::slice::from_ref(&draining)
        );
        time::resume();
        time::timeout(
            Duration::from_secs(1),
            actor.handle_turn_finished(TurnFinished {
                key,
                outcome: frozen.candidate.clone(),
                worker_error: None,
                checkpoint_error: None,
            }),
        )
        .await
        .expect("actor must not wait through a new cleanup budget");
        assert!(
            matches!(rx.await.unwrap(),TurnOutcome::Error{message} if message.contains("Unverified") && message.contains(&draining))
        );

        assert_eq!(directory.lookup(&live), Some(to));
        assert_eq!(directory.lookup(&draining), Some(from));
        assert!(parent.record_snapshot(&live).unwrap().termination.is_none());
        assert!(child.stop_reason(&draining).is_none());
        child
            .commit_terminal(&draining, exit, false, false, None)
            .unwrap();
        assert!(report.unresolved[0].cleanup_unconfirmed);
        child
            .commit_terminal(
                &live,
                tools::TerminationReason::Exited(0),
                false,
                false,
                None,
            )
            .unwrap();
        close_bg_actor(actor).await;
    }

    #[tokio::test]
    async fn bg_p1_b03_limit_conflict_preserves_scope_on_worker_failure() {
        use protocol::BackgroundReportReason::{MaxTurns, Stationarity};
        for stop in [MaxTurns, Stationarity] {
            let dir = tempfile::tempdir().unwrap();
            let (mut actor, key, rx, _events) = bg_actor(&dir).await;
            let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
            let live = running_job(&child, &key);
            let earlier = TurnKey {
                prompt_id: "previous".into(),
                generation: key.generation - 1,
            };
            let old = running_job(&child, &earlier);
            let request = BackgroundCheck::finish(
                &actor.turn_ctx,
                BackgroundTurnState::new(key.clone()),
                1,
                TurnOutcome::Empty,
                Some(stop),
            );
            let BackgroundAnswer::Ready(ticket) = actor.check_background_turn(request) else {
                panic!("limit")
            };
            ticket.transfer.as_ref().unwrap().prepare().await.unwrap();
            let another = running_job(&child, &earlier);
            assert!(matches!(
                actor.commit_background_turn(ticket),
                CommitAnswer::Retry
            ));
            stop_bg_worker(&mut actor).await;
            let (tx, report) = oneshot::channel();
            actor
                .turn_ctx
                .events
                .downgrade()
                .subscribe_report(&key.prompt_id, tx);
            actor
                .handle_turn_finished(TurnFinished {
                    key,
                    outcome: TurnOutcome::Error {
                        message: "commit conflicts exhausted".into(),
                    },
                    worker_error: None,
                    checkpoint_error: None,
                })
                .await;
            assert!(matches!(rx.await.unwrap(), TurnOutcome::Error { .. }));
            assert_eq!(report.await.unwrap().unwrap().reason, Some(stop));
            assert_eq!(directory.lookup(&live), Some(to));
            assert!(parent.record_snapshot(&live).unwrap().termination.is_none());
            for id in [&old, &another] {
                assert_eq!(directory.lookup(id), Some(from.clone()));
                assert!(child.stop_reason(id).is_none());
            }
            for id in [live, old, another] {
                child
                    .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
                    .unwrap();
            }
            close_bg_actor(actor).await;
        }
    }

    #[tokio::test]
    async fn bg_p1_b03_rejected_interaction_hands_off_unless_control_won() {
        for control in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut actor, key, rx, _events) = bg_actor(&dir).await;
            let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
            let id = running_job(&child, &key);
            stop_bg_worker(&mut actor).await;
            if control {
                let run = actor.running.as_mut().unwrap();
                run.pending = Some(PendingTurnTransition::Cancel {
                    drop_queue: false,
                    quiet_drop: false,
                });
                run.turn_cancel.cancel();
            }
            let outcome = TurnOutcome::RejectedInteraction {
                code: -32602,
                message: "invalid answer".into(),
            };
            actor
                .handle_turn_finished(TurnFinished {
                    key,
                    outcome: outcome.clone(),
                    worker_error: None,
                    checkpoint_error: None,
                })
                .await;
            assert_eq!(rx.await.unwrap(), outcome);
            assert_eq!(directory.lookup(&id), Some(if control { from } else { to }));
            let (owner, other) = if control {
                (&child, &parent)
            } else {
                (&parent, &child)
            };
            assert!(other.record_snapshot(&id).is_none());
            assert!(owner.stop_reason(&id).is_none());
            let snapshot = owner.record_snapshot(&id).unwrap();
            assert!(snapshot.termination.is_none() && snapshot.delivery.is_none());
            owner
                .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
                .unwrap();
            close_bg_actor(actor).await;
        }
    }

    #[tokio::test]
    async fn bg_p1_b03_guidance_and_pauses_keep_child_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        let (child, parent, directory, from, _) = setup_actor_transfer(&mut actor, &dir);
        let id = running_job(&child, &key);
        let owner = actor.turn_ctx.execution_owner_for_turn(&key.prompt_id);
        let guidance = actor.turn_ctx.pending_approval_guidance.clone();
        assert!(guidance.record(&owner, "continue".into()));
        guidance.close_turn(&owner);
        for outcome in [
            TurnOutcome::PermissionDenied,
            TurnOutcome::WaitingUser {
                question_id: "q".into(),
                message: "next?".into(),
            },
            TurnOutcome::Cancelled,
        ] {
            assert!(!actor.abnormal_worker_exit(&key, &outcome));
            actor.handoff_failed_worker(&key, &outcome).await;
            assert_eq!(directory.lookup(&id), Some(from.clone()));
            assert!(parent.record_snapshot(&id).is_none());
            assert!(child.stop_reason(&id).is_none());
        }
        assert_eq!(guidance.take(&owner).as_deref(), Some("continue"));
        child
            .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
            .unwrap();
        close_bg_actor(actor).await;
    }

    #[tokio::test]
    async fn bg_p1_b03_worker_error_with_cancelled_sampler_respects_host_decision() {
        for host_cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut actor, key, rx, _events) = bg_actor(&dir).await;
            let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
            let id = running_job(&child, &key);
            stop_bg_worker(&mut actor).await;
            let run = actor.running.as_mut().unwrap();
            run.turn_cancel.cancel();
            if host_cancel {
                run.pending = Some(PendingTurnTransition::Cancel {
                    drop_queue: false,
                    quiet_drop: false,
                });
            }
            let outcome = TurnOutcome::Error {
                message: "content budget exceeded".into(),
            };
            actor
                .handle_turn_finished(TurnFinished {
                    key,
                    outcome,
                    worker_error: None,
                    checkpoint_error: None,
                })
                .await;
            let result = rx.await.unwrap();
            if host_cancel {
                assert_eq!(directory.lookup(&id), Some(from));
                assert!(parent.record_snapshot(&id).is_none());
            } else {
                assert!(
                    matches!(result,TurnOutcome::Error{message} if message.contains("content budget exceeded"))
                );
                assert_eq!(directory.lookup(&id), Some(to));
                assert!(parent.record_snapshot(&id).unwrap().termination.is_none());
            }
            child
                .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
                .unwrap();
            close_bg_actor(actor).await;
        }
    }

    #[tokio::test]
    async fn bg_p1_b01_retention_persistence_failure_keeps_obligation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, rx, _events) = bg_actor(&dir).await;
        actor.turn_ctx.finish_policy = tools::FinishPolicy::InteractiveRoot;
        let tasks = actor.turn_ctx.bridge.tasks.clone();
        tasks.set_owner_session_id(actor.turn_ctx.executor_session_id.clone());
        let id = running_job(&tasks, &key);
        let mut state = BackgroundTurnState::new(key.clone());
        state.offered = vec![id.clone()];
        let candidate = TurnOutcome::Completed {
            final_text: serde_json::json!({"answer":"pending","retain_task_ids":[id]}).to_string(),
        };
        let mut request = BackgroundCheck::finish(&actor.turn_ctx, state, 1, candidate, None);
        request.block_limit_reached = true;
        let BackgroundAnswer::Ready(ticket) = actor.check_background_turn(request) else {
            panic!("valid reply at limit")
        };
        let CommitAnswer::Committed(cut) = actor.commit_background_turn(ticket) else {
            panic!("valid cut")
        };
        assert_eq!(
            cut.report.as_ref().unwrap().retained_task_ids,
            std::slice::from_ref(&id)
        );
        let (tx, report) = oneshot::channel();
        actor
            .turn_ctx
            .events
            .downgrade()
            .subscribe_report(&key.prompt_id, tx);
        stop_bg_worker(&mut actor).await;
        actor
            .handle_turn_finished(TurnFinished {
                key,
                outcome: TurnOutcome::Error {
                    message: "history write failed".into(),
                },
                worker_error: None,
                checkpoint_error: None,
            })
            .await;
        assert!(
            matches!(rx.await.unwrap(),TurnOutcome::Error{message} if message.contains("history write failed"))
        );
        let failed = report.await.unwrap().unwrap();
        assert!(failed.retained_task_ids.is_empty());
        assert_eq!(failed.unresolved[0].task_id, id);
        assert!(!tasks.is_retained(&id));
        tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
            .unwrap();
        close_bg_actor(actor).await;
    }

    fn review_check(
        actor: &mut SessionActor,
        key: &TurnKey,
        mode: Option<protocol::BackgroundReportReason>,
    ) -> BackgroundAnswer {
        let candidate = if mode.is_some() {
            TurnOutcome::Error {
                message: "original error".into(),
            }
        } else {
            TurnOutcome::Completed {
                final_text: "report".into(),
            }
        };
        let request = BackgroundCheck::finish(
            &actor.turn_ctx,
            BackgroundTurnState::new(key.clone()),
            1,
            candidate,
            mode,
        );
        actor.check_background_turn(request)
    }

    async fn review_noisy_handoff(mode: Option<protocol::BackgroundReportReason>) {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, rx, _events) = bg_actor(&dir).await;
        let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
        for reg in [&child, &parent] {
            if reg.log_store().is_none() {
                reg.set_log_store(Arc::new(
                    tools::TaskLogStore::new_persistent(
                        dir.path().join(reg.owner_session_id().unwrap()),
                        Default::default(),
                    )
                    .unwrap(),
                ));
            }
        }
        let mut jobs = [running_job(&child, &key), running_job(&child, &key)];
        jobs.sort();
        let [busy, quiet] = jobs;
        let mut changes = 0;
        let mut moved = false;
        for _ in 0..4 {
            let BackgroundAnswer::Ready(ticket) = review_check(&mut actor, &key, mode) else {
                break;
            };
            let Some(transfer) = ticket.transfer.clone() else {
                break;
            };
            let id = ticket.frozen.report.as_ref().unwrap().handoffs[0]
                .task
                .task_id
                .clone();
            transfer.prepare().await.unwrap();
            // Advance only A's log between every prepare and commit,
            // including B's. The global revision must stay meaningful.
            child.append_log_chunk(&busy, b"new\n");
            changes += 1;
            if id == busy {
                assert!(matches!(
                    actor.commit_background_turn(ticket),
                    CommitAnswer::Deferred
                ));
                assert_eq!(directory.lookup(&id), Some(from.clone()));
            } else {
                assert_eq!(id, quiet);
                assert!(
                    matches!(actor.commit_background_turn(ticket),CommitAnswer::Transferred(reason) if reason==mode)
                );
                transfer.publish().await.unwrap();
                moved = true;
                break;
            }
        }
        assert!(
            moved,
            "a hot log starved the independent task after {changes} stale cuts"
        );
        assert_eq!(changes, 2, "B must be next after deferring A");
        assert_eq!(directory.lookup(&quiet), Some(to.clone()));
        assert_eq!(directory.lookup(&busy), Some(from.clone()));
        assert!(parent.stop_reason(&quiet).is_none());
        assert!(parent
            .record_snapshot(&quiet)
            .unwrap()
            .termination
            .is_none());
        assert_eq!(actor.running.as_ref().unwrap().task_handoffs.len(), 1);
        if mode.is_none() {
            let BackgroundAnswer::ContinueWithEvidence(e) = review_check(&mut actor, &key, None)
            else {
                panic!("only A must block this submission")
            };
            let reminder = e.reminder.unwrap();
            assert!(reminder.content.contains(&busy) && !reminder.content.contains(&quiet));
            assert_eq!(e.cut.report.unresolved[0].task_id, busy);
            assert_eq!(e.cut.report.handoffs[0].task.task_id, quiet);
            assert!(child.stop_reason(&busy).is_none());
            child.bind_stop_request("next submission", &Default::default());
            let BackgroundAnswer::Ready(next) = review_check(&mut actor, &key, None) else {
                panic!("fresh answer")
            };
            let reservation = next.transfer.clone().unwrap();
            reservation.prepare().await.unwrap();
            assert!(matches!(
                actor.commit_background_turn(next),
                CommitAnswer::Transferred(None)
            ));
            reservation.publish().await.unwrap();
            assert_eq!(directory.lookup(&busy), Some(to));
            assert_eq!(
                parent.read_task_log_page(&busy, 0, 100).unwrap().content,
                "new\n".repeat(changes)
            );
        } else {
            let BackgroundAnswer::Ready(last) = review_check(&mut actor, &key, mode) else {
                panic!("failed worker")
            };
            assert!(last.transfer.is_none());
            let CommitAnswer::Committed(frozen) = actor.commit_background_turn(last) else {
                panic!("original failure")
            };
            assert!(
                matches!(&frozen.candidate,TurnOutcome::Error{message} if message.contains("original error"))
            );
            let r = frozen.report.as_ref().unwrap();
            assert_eq!(r.unresolved.len(), 1);
            assert_eq!(r.unresolved[0].task_id, busy);
            assert_eq!(r.handoffs[0].task.task_id, quiet);
            // Exercise the real worker finalization. Publish A's terminal
            // only after the host has actually requested the stop.
            let signal = child.stop_notify(&busy).unwrap();
            let registry = child.clone();
            let id = busy.clone();
            child.attach_waiter(
                &busy,
                tokio::spawn(async move {
                    signal.notified().await;
                    let reason = registry.stop_reason(&id).unwrap();
                    registry
                        .commit_terminal(&id, reason, false, false, None)
                        .unwrap();
                }),
            );
            stop_bg_worker(&mut actor).await;
            actor
                .handle_turn_finished(TurnFinished {
                    key,
                    outcome: frozen.candidate.clone(),
                    worker_error: None,
                    checkpoint_error: None,
                })
                .await;
            assert!(
                matches!(rx.await.unwrap(),TurnOutcome::Error{message} if message.contains("original error"))
            );
            assert_eq!(
                child
                    .record_snapshot(&busy)
                    .unwrap()
                    .confirmed_termination(),
                Some(&tools::TerminationReason::SessionClosed)
            );
            assert!(parent.stop_reason(&quiet).is_none());
            assert!(parent
                .record_snapshot(&quiet)
                .unwrap()
                .termination
                .is_none());
        }
        if mode.is_none() {
            parent
                .commit_terminal(
                    &busy,
                    tools::TerminationReason::Exited(0),
                    false,
                    false,
                    None,
                )
                .unwrap();
        }
        parent
            .commit_terminal(
                &quiet,
                tools::TerminationReason::Exited(0),
                false,
                false,
                None,
            )
            .unwrap();
        close_bg_actor(actor).await;
    }

    #[tokio::test]
    async fn bg_p1_review_noisy_log_normal() {
        review_noisy_handoff(None).await;
    }

    #[tokio::test]
    async fn bg_p1_review_noisy_log_fallback() {
        review_noisy_handoff(Some(protocol::BackgroundReportReason::DeliveryError)).await;
        review_noisy_handoff(Some(protocol::BackgroundReportReason::MaxTurns)).await;
    }

    #[tokio::test]
    async fn bg_p1_review_noisy_log_global_change_still_invalidates_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
        let busy = running_job(&child, &key);
        let first = bg_ticket(&mut actor, &key);
        first.transfer.as_ref().unwrap().prepare().await.unwrap();
        child.append_log_chunk(&busy, b"latest");
        let other = running_job(&child, &key);
        assert!(matches!(
            actor.commit_background_turn(first),
            CommitAnswer::Retry
        ));
        assert!(!directory.storage_declined(&busy, &from));
        for id in [&busy, &other] {
            assert_eq!(directory.lookup(id), Some(from.clone()));
            assert!(parent.record_snapshot(id).is_none());
        }
        let next = bg_ticket(&mut actor, &key);
        next.transfer.as_ref().unwrap().prepare().await.unwrap();
        assert!(matches!(
            actor.commit_background_turn(next),
            CommitAnswer::Transferred(None)
        ));
        assert_eq!(directory.lookup(&busy), Some(to));
        for id in [busy, other] {
            child
                .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
                .unwrap();
        }
        close_bg_actor(actor).await;
    }

    #[tokio::test]
    async fn bg_p1_review_stall_during_handoff_preparation() {
        use tokio::time::{self, Duration};
        for mode in [
            None,
            Some(protocol::BackgroundReportReason::MaxTurns),
            Some(protocol::BackgroundReportReason::DeliveryError),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
            let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
            time::pause();
            let id = running_job(&child, &key);
            time::advance(Duration::from_secs(119)).await;
            assert!(child.stall_round(&id).is_none());
            let BackgroundAnswer::Ready(ticket) = review_check(&mut actor, &key, mode) else {
                panic!("expected 119 s ticket")
            };
            let notify = child.stall_notify();
            let pending = notify.notified();
            ticket.transfer.as_ref().unwrap().prepare().await.unwrap();
            time::advance(Duration::from_secs(1)).await;
            time::timeout(Duration::from_millis(2), pending)
                .await
                .unwrap();
            let round = child.stall_round(&id).unwrap();
            assert!(!child.stall_reminded(&id));
            let result = actor.commit_background_turn(ticket);
            if mode.is_none() {
                assert!(
                    matches!(result, CommitAnswer::Retry),
                    "119 s ticket skipped first stall reminder"
                );
                assert_eq!(directory.lookup(&id), Some(from));
                let BackgroundAnswer::ContinueWithEvidence(e) =
                    review_check(&mut actor, &key, None)
                else {
                    panic!("remind first")
                };
                let r = e.reminder.unwrap();
                assert_eq!(r.stall_rounds.get(&id), Some(&round));
                assert!(child.mark_stall_reminded(&id, round));
                let BackgroundAnswer::Ready(next) = review_check(&mut actor, &key, None) else {
                    panic!("second submission")
                };
                next.transfer.as_ref().unwrap().prepare().await.unwrap();
                let pending = notify.notified();
                time::advance(Duration::from_secs(120)).await;
                time::timeout(Duration::from_millis(2), pending)
                    .await
                    .unwrap();
                assert_eq!(child.stall_round(&id), Some(round));
                assert!(matches!(
                    actor.commit_background_turn(next),
                    CommitAnswer::Transferred(None)
                ));
                assert!(parent.stall_reminded(&id));
            } else {
                assert!(matches!(result,CommitAnswer::Transferred(reason) if reason==mode));
            }
            assert_eq!(directory.lookup(&id), Some(to));
            assert!(parent.stop_reason(&id).is_none());
            time::resume();
            parent
                .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
                .unwrap();
            close_bg_actor(actor).await;
        }
    }

    #[tokio::test]
    async fn bg_p1_b04_mixed_transfer_stall_and_failed_item_are_independent() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        let (child, parent, directory, from, to) = setup_actor_transfer(&mut actor, &dir);
        tokio::time::pause();
        let stalled = running_job(&child, &key);
        let notify = child.stall_notify();
        let published = notify.notified();
        tokio::time::advance(Duration::from_secs(120)).await;
        tokio::time::timeout(Duration::from_millis(2), published)
            .await
            .unwrap();
        let round = child.stall_round(&stalled).unwrap();
        let ok = running_job(&child, &key);
        let failed = running_job(&child, &key);
        directory
            .reserve_transfer(std::slice::from_ref(&failed), &from, &to)
            .unwrap()
            .decline();
        let pass = bg_ticket(&mut actor, &key);
        pass.transfer.as_ref().unwrap().prepare().await.unwrap();
        assert!(matches!(
            actor.commit_background_turn(pass),
            CommitAnswer::Transferred(_)
        ));
        assert_eq!(directory.lookup(&ok), Some(to.clone()));
        for _ in 0..2 {
            let state = BackgroundTurnState::new(key.clone());
            let request = BackgroundCheck::finish(
                &actor.turn_ctx,
                state,
                1,
                TurnOutcome::Completed {
                    final_text: "report".into(),
                },
                None,
            );
            let BackgroundAnswer::ContinueWithEvidence(e) = actor.check_background_turn(request)
            else {
                panic!("should block")
            };
            let r = e.reminder.unwrap();
            assert_eq!(r.stall_rounds.get(&stalled), Some(&round));
            assert!(
                r.content.contains(&failed)
                    && r.content.contains(&stalled)
                    && !r.content.contains(&ok)
            );
            assert!(!child.stall_reminded(&stalled));
        }
        assert!(child.mark_stall_reminded(&stalled, round));
        tokio::time::advance(Duration::from_secs(120)).await;
        let pass = bg_ticket(&mut actor, &key);
        pass.transfer.as_ref().unwrap().prepare().await.unwrap();
        assert!(matches!(
            actor.commit_background_turn(pass),
            CommitAnswer::Transferred(_)
        ));
        assert_eq!(directory.lookup(&stalled), Some(to));
        assert!(parent.stall_reminded(&stalled));
        assert_eq!(directory.lookup(&failed), Some(from));
        assert_eq!(actor.running.as_ref().unwrap().task_handoffs.len(), 2);
        for id in [ok, failed, stalled] {
            child
                .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
                .unwrap();
        }
        tokio::time::resume();
        close_bg_actor(actor).await;
    }

    async fn service_order(exit_first: bool, cancel: bool, retry_delivery: bool) {
        use tools::{OwnerKey, TaskDirectory, TaskRegistry, TerminationReason::Exited};
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, rx, _events) = bg_actor(&dir).await;
        actor.turn_ctx.finish_policy = tools::FinishPolicy::ChildBlock;
        let child = actor.turn_ctx.bridge.tasks.clone();
        let parent = Arc::new(TaskRegistry::new());
        let from = OwnerKey {
            session_id: child.owner_session_id().unwrap_or_else(|| "worker".into()),
            generation: 1,
        };
        child.set_owner_session_id(from.session_id.clone());
        let to = OwnerKey {
            session_id: "receiver".into(),
            generation: 1,
        };
        parent.set_owner_session_id(to.session_id.clone());
        if child.log_store().is_some() {
            parent.set_log_store(Arc::new(
                tools::TaskLogStore::new_persistent(
                    dir.path().join("parent.jsonl"),
                    Default::default(),
                )
                .unwrap(),
            ));
        }
        let directory = Arc::new(TaskDirectory::default());
        directory.bind(from.clone(), Some(to.session_id.clone()), &child);
        directory.bind(to.clone(), None, &parent);
        child.set_supervisor(Arc::new(ServiceTree {
            dir: directory.clone(),
            child: from.clone(),
        }));
        let id = child.register_reserved(
            child
                .reserve_capacity()
                .unwrap()
                .with_origin(tools::TaskOriginRef {
                    origin_session_id: from.session_id.clone(),
                    origin_agent_path: "/root/worker".into(),
                    started_turn_id: "t1".into(),
                    generation: 1,
                }),
            "retain me".into(),
            0,
            Default::default(),
            None,
        );
        let inbox = Arc::new(RaceInbox::default());
        inbox.probe.lock().unwrap().receiver = Some(to.clone());
        actor.turn_ctx.inbox_drainer = Some(inbox.clone());
        let stale = bg_ticket(&mut actor, &key);
        inbox.probe.lock().unwrap().receiver = None;
        assert!(matches!(
            actor.commit_background_turn(stale),
            CommitAnswer::Retry
        ));
        assert_eq!(directory.lookup(&id), Some(from.clone()));
        inbox.probe.lock().unwrap().receiver = Some(to.clone());
        let ticket = bg_ticket(&mut actor, &key);
        // The ticket is the barrier between check and freeze. Commit can
        // race only after the receiver has actually reserved its slot.
        ticket.transfer.as_ref().unwrap().prepare().await.unwrap();
        let publish = || {
            child
                .commit_terminal(&id, Exited(7), false, false, None)
                .unwrap()
        };
        if cancel {
            actor.running.as_ref().unwrap().turn_cancel.cancel();
            assert!(matches!(
                actor.commit_background_turn(ticket),
                CommitAnswer::Interrupted
            ));
            assert_eq!(directory.lookup(&id), Some(from));
            publish();
            close_bg_actor(actor).await;
            return;
        }
        let (r, owner) = if exit_first {
            publish();
            assert!(matches!(
                actor.commit_background_turn(ticket),
                CommitAnswer::Retry
            ));
            assert!(actor.running.as_ref().unwrap().frozen.is_none());
            (&child, from)
        } else {
            let duplicate = ticket.clone();
            assert!(matches!(
                actor.commit_background_turn(ticket),
                CommitAnswer::Transferred(_)
            ));
            let final_ticket = bg_ticket(&mut actor, &key);
            assert!(matches!(
                actor.commit_background_turn(final_ticket),
                CommitAnswer::Committed(_)
            ));
            let receipts = &actor.running.as_ref().unwrap().task_handoffs;
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].task.task_id, id);
            assert_eq!(receipts[0].owner_session_id, to.session_id);
            assert!(receipts[0].task.exit_code.is_none());
            assert!(!matches!(
                actor.commit_background_turn(duplicate),
                CommitAnswer::Committed(_)
            ));
            publish();
            (&parent, to)
        };
        assert_eq!(directory.lookup(&id), Some(owner.clone()));
        let snapshots = [&child, &parent]
            .into_iter()
            .filter_map(|r| r.record_snapshot(&id))
            .collect::<Vec<_>>();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].termination, Some(Exited(7)));
        let mut c = super::super::tasks::SessionTaskCoordinator::new();
        c.on_task_completed(tools::TaskCompleteEvent {
            id: id.clone(),
            snapshot: snapshots[0].clone(),
        });
        if !exit_first && retry_delivery {
            c.commit_rewind_view(2, &[], r, &Default::default());
            assert_eq!(
                c.quarantined_count(),
                0,
                "idle receiver owns the task across rewind"
            );
        }
        let (draft, ids) = c.reserve_next_batch(1, 16384).unwrap();
        if retry_delivery {
            c.rollback_reservation(&ids, &draft.delivery_id);
            let (retry, retried) = c.reserve_next_batch(1, 16384).unwrap();
            assert_eq!(retry.delivery_id, draft.delivery_id);
            assert_eq!(ids, retried);
        }
        c.commit_batch_delivered(&ids, &draft.delivery_id, 1, None, r);
        let delivered = r.record_snapshot(&id).unwrap().delivery.unwrap();
        assert_eq!(delivered.owner_session_id, Some(owner.session_id));
        assert_eq!(delivered.task_id, id);
        assert_eq!(c.delivered_count(), 1);
        assert!(c.reserve_next_batch(1, 16384).is_none());
        if !exit_first {
            stop_bg_worker(&mut actor).await;
            actor
                .handle_turn_finished(TurnFinished {
                    key,
                    outcome: TurnOutcome::Empty,
                    worker_error: None,
                    checkpoint_error: Some("late failure".into()),
                })
                .await;
            assert!(matches!(rx.await.unwrap(), TurnOutcome::Completed { .. }));
        }
        close_bg_actor(actor).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_p1_commit_order() {
        service_order(false, false, false).await;
        service_order(true, false, false).await;
        service_order(false, true, false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_p1_delivery_retry() {
        service_order(false, false, true).await;
    }

    fn bg_ticket(actor: &mut SessionActor, key: &TurnKey) -> EndTicket {
        let request = BackgroundCheck::finish(
            &actor.turn_ctx,
            BackgroundTurnState::new(key.clone()),
            1,
            TurnOutcome::Completed {
                final_text: "original".into(),
            },
            None,
        );
        let BackgroundAnswer::Ready(ticket) = actor.check_background_turn(request) else {
            panic!("expected end ticket")
        };
        ticket
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_commit_races() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, _rx, _events) = bg_actor(&dir).await;
        let ticket = bg_ticket(&mut actor, &key);
        assert!(!actor.running.as_ref().unwrap().injection_closed);
        let tasks = actor.turn_ctx.bridge.tasks.clone();
        let id = tasks.register_reserved_full(
            tasks.reserve_capacity().unwrap(),
            "service".into(),
            0,
            Default::default(),
            None,
            None,
            None,
            tools::TaskRegistration::background(true),
        );
        assert!(matches!(
            actor.commit_background_turn(ticket),
            CommitAnswer::Retry
        ));
        let ticket = bg_ticket(&mut actor, &key);
        tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
            .unwrap();
        assert!(matches!(
            actor.commit_background_turn(ticket),
            CommitAnswer::Retry
        ));
        let ticket = bg_ticket(&mut actor, &key);
        let (reply, _queued) = oneshot::channel();
        actor.enqueue_prompt("t2".into(), bg_prompt(), reply, None);
        assert!(matches!(
            actor.commit_background_turn(ticket),
            CommitAnswer::Retry
        ));
        let ticket = bg_ticket(&mut actor, &key);
        let duplicate = ticket.clone();
        let CommitAnswer::Committed(frozen) = actor.commit_background_turn(ticket) else {
            panic!()
        };
        assert_eq!(
            frozen.report.as_ref().unwrap().detached_finished[0].exit_code,
            Some(7)
        );
        assert!(!actor.admit_steer_target(&key));
        assert!(!matches!(
            actor.commit_background_turn(duplicate),
            CommitAnswer::Committed(_)
        ));
        close_bg_actor(actor).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_finalize_once() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, key, rx, _events) = bg_actor(&dir).await;
        let ticket = bg_ticket(&mut actor, &key);
        assert!(matches!(
            actor.commit_background_turn(ticket),
            CommitAnswer::Committed(_)
        ));
        let (tx, mut receipt) = oneshot::channel();
        actor
            .turn_ctx
            .events
            .downgrade()
            .subscribe_report(&key.prompt_id, tx);
        let mut stale = key.clone();
        stale.generation += 1;
        actor
            .handle_turn_finished(TurnFinished {
                key: stale,
                outcome: TurnOutcome::Empty,
                worker_error: None,
                checkpoint_error: None,
            })
            .await;
        assert!(actor.running.is_some());
        assert!(matches!(
            receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        stop_bg_worker(&mut actor).await;
        actor
            .handle_turn_finished(TurnFinished {
                key,
                outcome: TurnOutcome::Empty,
                worker_error: Some("worker panic".into()),
                checkpoint_error: Some("checkpoint failed".into()),
            })
            .await;
        let TurnOutcome::Error { message } = rx.await.unwrap() else {
            panic!()
        };
        assert!(receipt.try_recv().unwrap().is_none());
        assert!(message.starts_with("worker panic") && message.contains("checkpoint failed"));
        close_bg_actor(actor).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_finalize_once_preserves_stop_and_rejects_late_success() {
        for candidate in [
            TurnOutcome::Cancelled,
            TurnOutcome::Error {
                message: "first".into(),
            },
            TurnOutcome::Completed {
                final_text: "original".into(),
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut actor, key, rx, _events) = bg_actor(&dir).await;
            let check = BackgroundCheck::finish(
                &actor.turn_ctx,
                BackgroundTurnState::new(key.clone()),
                1,
                candidate.clone(),
                None,
            );
            let BackgroundAnswer::Ready(ticket) = actor.check_background_turn(check) else {
                panic!()
            };
            assert!(matches!(
                actor.commit_background_turn(ticket),
                CommitAnswer::Committed(_)
            ));
            actor.running.as_ref().unwrap().turn_cancel.cancel();
            let failure = (!matches!(candidate, TurnOutcome::Completed { .. }))
                .then(|| "secondary".to_owned());
            stop_bg_worker(&mut actor).await;
            actor
                .handle_turn_finished(TurnFinished {
                    key,
                    outcome: TurnOutcome::Completed {
                        final_text: "late".into(),
                    },
                    worker_error: None,
                    checkpoint_error: failure,
                })
                .await;
            let result = rx.await.unwrap();
            if matches!(candidate, TurnOutcome::Error { .. }) {
                assert_eq!(
                    result,
                    TurnOutcome::Error {
                        message: "first\nsecondary".into()
                    }
                );
            } else {
                assert_eq!(result, candidate);
            }
            close_bg_actor(actor).await;
        }
    }

    #[test]
    fn edited_skill_text_updates_executed_arguments() {
        assert_eq!(edited_skill_args("review", "/skills review tests"), "tests");
        assert_eq!(
            edited_skill_args("review", "/review tests\nmore"),
            "tests\nmore"
        );
        assert_eq!(
            edited_skill_args("review", "new freeform arguments"),
            "new freeform arguments"
        );
        assert_eq!(edited_skill_args("review", "/other tests"), "/other tests");
    }

    #[test]
    fn publish_queue_state_after_enqueue_includes_text_and_fifo_order() {
        let (b_tx, _) = oneshot::channel();
        let (c_tx, _) = oneshot::channel();
        let long = format!("{}\nignored", "x".repeat(90));
        let queued = VecDeque::from([
            QueuedPrompt {
                prompt_id: "B".into(),
                request: TurnRequest::Prompt {
                    text: long.clone(),
                    image_spans: Vec::new(),
                    mention_source: MentionSource::Prompt,
                },
                respond_to: b_tx,
                inject_target: None,
                lease_id: None,
                client_submission: None,
                accepted_to: None,
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
                execution_permit: None,
                strict_steer: false,
                skill: None,
                is_approval_guidance: false,
            },
            QueuedPrompt {
                prompt_id: "C".into(),
                request: TurnRequest::Skill {
                    name: "review".into(),
                    args: "src".into(),
                    original_input: "/skill review src".into(),
                    image_spans: Vec::new(),
                    scan_mentions: true,
                },
                respond_to: c_tx,
                inject_target: None,
                lease_id: None,
                client_submission: None,
                accepted_to: None,
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
                execution_permit: None,
                strict_steer: false,
                skill: None,
                is_approval_guidance: false,
            },
        ]);
        let views: Vec<_> = queued.iter().map(queued_prompt_view).collect();
        assert_eq!(
            views,
            vec![
                QueuedPromptView {
                    prompt_id: "B".into(),
                    preview: "x".repeat(80),
                    text: long,
                    image_spans: Vec::new(),
                    kind: QueuedKind::Prompt,
                    inject: false,
                    leased: false,
                },
                QueuedPromptView {
                    prompt_id: "C".into(),
                    preview: "/skill review src".into(),
                    text: "/skill review src".into(),
                    image_spans: Vec::new(),
                    kind: QueuedKind::Skill,
                    inject: false,
                    leased: false,
                },
            ]
        );
    }
    #[tokio::test]
    async fn waiting_answer_rechecks_admission_after_paused_history_commit() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revoked-waiting.jsonl");
        let budget = protocol::ContentBudget::new(2048, 8 * 1024 * 1024);
        let chat = chat::ChatStateHandle::spawn_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        let mut question = protocol::ConversationItem::tool_result("call", "waiting");
        if let protocol::ConversationItem::ToolResult(result) = &mut question {
            result.control = Some(protocol::WaitingUserControl {
                version: 1,
                question_id: "q".into(),
                call_id: "call".into(),
                message: "answer?".into(),
                consumed: false,
            });
        }
        chat.push_item(question).await.unwrap();
        let before = tokio::fs::read(&path).await.unwrap();
        let epoch = chat.history_epoch().await.unwrap();
        let (sampler, probe) =
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("unexpected", vec![]),
                },
            ])]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::allow_all()),
            crate::SessionWiring::new(protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "provider",
                "model",
            ))
            .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget)),
        );
        let revoked = Arc::new(AtomicBool::new(false));
        let check = revoked.clone();
        *handle.hub().turn_admission.lock().unwrap() = Some(Arc::new(move |_| {
            if check.load(Ordering::SeqCst) {
                Err("provider access revoked".into())
            } else {
                Ok(())
            }
        }));
        let mut events = handle.subscribe().unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let observed = started.clone();
        let drain = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if matches!(event, SessionEvent::PromptStarted { .. }) {
                    observed.store(true, Ordering::SeqCst);
                }
                events.finish_write();
            }
        });
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
        struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
        impl Drop for ReleaseOnDrop<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _release = ReleaseOnDrop(&gate);
        let (respond_to, response) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "answer".into(),
            text: "answer".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
            .await
            .unwrap();
        revoked.store(true, Ordering::SeqCst);
        gate.release();
        let outcome = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(chat.history_epoch().await.unwrap(), epoch);
        assert_eq!(
            tokio::fs::read(&path).await.unwrap(),
            before,
            "denied admission must preserve the unconsumed question"
        );
        assert!(chat.items().await.unwrap().iter().any(
            |item| matches!(item, protocol::ConversationItem::ToolResult(result)
            if result.control.as_ref().is_some_and(|control| !control.consumed))
        ));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Error { .. }),
            "revoked admission must fail the answer: {outcome:?}"
        );
        assert!(
            !started.load(Ordering::SeqCst),
            "revoked admission cannot publish a running turn"
        );
        assert_eq!(
            probe.submits.load(Ordering::SeqCst),
            0,
            "revoked admission cannot start the sampler"
        );
    }

    #[tokio::test]
    async fn waiting_answer_rechecks_admission_after_guard_before_rename() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revoked-after-guard.jsonl");
        let budget = protocol::ContentBudget::new(2048, 8 * 1024 * 1024);
        let chat = chat::ChatStateHandle::spawn_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        let mut question = protocol::ConversationItem::tool_result("call", "waiting");
        if let protocol::ConversationItem::ToolResult(result) = &mut question {
            result.control = Some(protocol::WaitingUserControl {
                version: 1,
                question_id: "q".into(),
                call_id: "call".into(),
                message: "answer?".into(),
                consumed: false,
            });
        }
        chat.push_item(question).await.unwrap();
        let before = tokio::fs::read(&path).await.unwrap();
        let epoch = chat.history_epoch().await.unwrap();
        let (sampler, probe) =
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("unexpected", vec![]),
                },
            ])]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::allow_all()),
            crate::SessionWiring::new(protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "provider",
                "model",
            ))
            .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget)),
        );
        let revoked = Arc::new(AtomicBool::new(false));
        let check = revoked.clone();
        *handle.hub().turn_admission.lock().unwrap() = Some(Arc::new(move |_| {
            if check.load(Ordering::SeqCst) {
                Err("provider access revoked".into())
            } else {
                Ok(())
            }
        }));
        let mut events = handle.subscribe().unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let observed = started.clone();
        let drain = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if matches!(event, SessionEvent::PromptStarted { .. }) {
                    observed.store(true, Ordering::SeqCst);
                }
                events.finish_write();
            }
        });
        let gate =
            chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterPrecondition);
        struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
        impl Drop for ReleaseOnDrop<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _release = ReleaseOnDrop(&gate);
        let (respond_to, response) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "answer".into(),
            text: "answer".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
            .await
            .unwrap();
        revoked.store(true, Ordering::SeqCst);
        gate.release();
        let outcome = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(chat.history_epoch().await.unwrap(), epoch);
        assert_eq!(
            tokio::fs::read(&path).await.unwrap(),
            before,
            "denied admission must preserve the unconsumed question"
        );
        assert!(chat.items().await.unwrap().iter().any(
            |item| matches!(item, protocol::ConversationItem::ToolResult(result)
            if result.control.as_ref().is_some_and(|control| !control.consumed))
        ));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Error { .. }),
            "revoked admission must fail the answer: {outcome:?}"
        );
        assert!(
            !started.load(Ordering::SeqCst),
            "revoked admission cannot publish a running turn"
        );
        assert_eq!(
            probe.submits.load(Ordering::SeqCst),
            0,
            "revoked admission cannot start the sampler"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiting_answer_keeps_the_actual_guarded_permit_after_revocation() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct Source {
            authority: sampler::SamplingAuthority,
            config: sampler::SamplerConfig,
            revoked: Arc<AtomicBool>,
            begins: AtomicUsize,
        }
        impl sampler::SamplingAccess for Source {
            fn owner(&self) -> sampler::SamplingOwner {
                self.authority.owner()
            }
            fn begin_turn(
                &self,
                scope: &protocol::ProviderScope,
            ) -> Result<sampler::SamplingPermit, sampler::SamplingAccessError> {
                self.begins.fetch_add(1, Ordering::SeqCst);
                if self.revoked.load(Ordering::SeqCst) || scope != &self.config.provider_scope {
                    return Err(sampler::SamplingAccessError::AuthRequired);
                }
                self.authority.issue(1, self.config.clone())
            }
            fn is_current(&self, _permit: &sampler::SamplingPermit) -> bool {
                !self.revoked.load(Ordering::SeqCst)
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let observed_hits = hits.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0; 64 * 1024];
            let n = stream.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..n]).to_ascii_lowercase();
            assert!(request.starts_with("post "));
            assert!(request.contains("authorization: bearer synthetic-claim-token"));
            observed_hits.fetch_add(1, Ordering::SeqCst);
            let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"CLAIMED_TURN_OK\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let scope = protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "provider",
            "model",
        );
        let config = sampler::SamplerConfig {
            base_url: format!("http://{address}/v1"),
            api_key: Some("synthetic-claim-token".into()),
            model: "model".into(),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::Bearer,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
            context_window: 32000,
            context_window_overridden: true,
            max_completion_tokens: 4000,
            max_completion_tokens_overridden: true,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            generation: 0,
            provider_scope: scope.clone(),
        };
        let revoked = Arc::new(AtomicBool::new(false));
        let source = Arc::new(Source {
            authority: sampler::SamplingAuthority::new(),
            config: config.clone(),
            revoked: revoked.clone(),
            begins: AtomicUsize::new(0),
        });
        let sampler = sampler::SamplerHandle::spawn_with_access(config, source.clone());
        let sampler_probe = sampler.clone();
        // Sampler startup has a separate discovery permit even when discovery
        // is disabled; count it before the waiting-answer turn begins.
        tokio::time::timeout(Duration::from_secs(3), async {
            while source.begins.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("startup discovery permit");
        let baseline = source.begins.load(Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guarded-waiting.jsonl");
        let budget = protocol::ContentBudget::new(2048, 8 * 1024 * 1024);
        let chat = chat::ChatStateHandle::spawn_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        chat.push_item(protocol::ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "call".into(),
                name: "ask_user".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        let mut question = protocol::ConversationItem::tool_result("call", "waiting");
        if let protocol::ConversationItem::ToolResult(result) = &mut question {
            result.control = Some(protocol::WaitingUserControl {
                version: 1,
                question_id: "q".into(),
                call_id: "call".into(),
                message: "answer?".into(),
                consumed: false,
            });
        }
        chat.push_item(question).await.unwrap();
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::allow_all()),
            crate::SessionWiring::new(scope)
                .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget)),
        );
        let mut events = handle.subscribe().unwrap();
        let drain = tokio::spawn(async move {
            while events.recv().await.is_some() {
                events.finish_write();
            }
        });
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterAdmission);
        struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
        impl Drop for ReleaseOnDrop<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _release = ReleaseOnDrop(&gate);
        let (respond_to, response) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "answer".into(),
            text: "answer".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
            .await
            .unwrap();
        assert_eq!(
            source.begins.load(Ordering::SeqCst),
            baseline + 1,
            "the actual guarded turn permit is already issued"
        );
        revoked.store(true, Ordering::SeqCst);
        gate.release();
        let outcome = tokio::time::timeout(Duration::from_secs(8), response)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "already admitted turn must complete: {outcome:?}"
        );
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the claimed credential reached the actual model endpoint once"
        );
        assert_eq!(
            source.begins.load(Ordering::SeqCst),
            baseline + 1,
            "the worker reused the exact admitted turn permit"
        );
        assert!(
            matches!(
                sampler_probe.begin_execution(),
                Err(sampler::SamplingAccessError::AuthRequired)
            ),
            "the next turn cannot reacquire the revoked authority"
        );
        assert!(chat.items().await.unwrap().iter().any(
            |item| matches!(item, protocol::ConversationItem::ToolResult(result)
            if result.control.as_ref().is_some_and(|control| control.consumed))
        ));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiting_answer_writer_reopen_failure_never_loses_the_question() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("waiting-reopen.jsonl");
        let budget = protocol::ContentBudget::new(2048, 8 * 1024 * 1024);
        let chat = chat::ChatStateHandle::spawn_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        chat.push_item(protocol::ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "call".into(),
                name: "ask_user".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        let mut question = protocol::ConversationItem::tool_result("call", "waiting");
        if let protocol::ConversationItem::ToolResult(result) = &mut question {
            result.control = Some(protocol::WaitingUserControl {
                version: 1,
                question_id: "q".into(),
                call_id: "call".into(),
                message: "answer?".into(),
                consumed: false,
            });
        }
        chat.push_item(question).await.unwrap();
        let before = tokio::fs::read(&path).await.unwrap();
        let (sampler, probe) =
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("answer complete", vec![]),
                },
            ])]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::allow_all()),
            crate::SessionWiring::new(protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "provider",
                "model",
            ))
            .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget)),
        );
        let mut events = handle.subscribe().unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let observed = started.clone();
        let drain = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if matches!(event, SessionEvent::PromptStarted { .. }) {
                    observed.store(true, Ordering::SeqCst);
                }
                events.finish_write();
            }
        });
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterAdmission);
        let installed =
            chat::arm_writer_pause_for_test(&path, chat::WriterPause::WaitingWriterInstalled);
        struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
        impl Drop for ReleaseOnDrop<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _release = ReleaseOnDrop(&gate);
        let _release_installed = ReleaseOnDrop(&installed);
        let (respond_to, response) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "answer".into(),
            text: "answer".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
            .await
            .unwrap();
        chat::persist_fault::fail_reopen_after_rewrite_for(path.clone());
        chat::persist_fault::fail_reopen_after_rewrite_for(path.clone());
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), installed.wait_entered())
            .await
            .expect("actual replacement writer is installed");
        assert!(
            chat::persist_fault::take_fail_reopen_after_rewrite(&path),
            "the waiting commit did not need the first fallible post-rename reopen"
        );
        assert!(
            chat::persist_fault::take_fail_reopen_after_rewrite(&path),
            "the waiting commit did not need the second fallible post-rename reopen"
        );
        installed.release();
        let outcome = tokio::time::timeout(Duration::from_secs(8), response)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        assert!(
            started.load(Ordering::SeqCst) && probe.submits.load(Ordering::SeqCst) == 1,
            "successful continuation must actually start and sample"
        );
        let raw = tokio::fs::read(&path).await.unwrap();
        assert_ne!(raw, before);
        assert!(String::from_utf8_lossy(&raw).contains("\"consumed\":true"));
        let _ = handle.shutdown().await;
        let _ = handle.shutdown_history().await;
        drop(handle);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropped_waiting_turn_owner_cannot_commit_the_pending_question() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dropped-owner.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        let mut question = protocol::ConversationItem::tool_result("call", "waiting");
        if let protocol::ConversationItem::ToolResult(result) = &mut question {
            result.control = Some(protocol::WaitingUserControl {
                version: 1,
                question_id: "q".into(),
                call_id: "call".into(),
                message: "answer?".into(),
                consumed: false,
            });
        }
        chat.push_item(question).await.unwrap();
        let before = tokio::fs::read(&path).await.unwrap();
        let epoch = chat.history_epoch().await.unwrap();
        let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterAdmission);
        struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
        impl Drop for ReleaseOnDrop<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _release = ReleaseOnDrop(&gate);
        let hub = super::SessionHub::new();
        let owner = hub.register_immediate_turn_cancel(None);
        let shared = owner.shared();
        let task_chat = chat.clone();
        let task = tokio::spawn(async move {
            let result = task_chat
                .consume_waiting_questions_with_admission(
                    || true,
                    || true,
                    move |from, to| shared.commit(from, to),
                )
                .await;
            drop(owner);
            result
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        gate.release();
        let history = tokio::time::timeout(Duration::from_secs(5), chat.items())
            .await
            .unwrap()
            .unwrap();
        assert!(history.iter().any(
            |item| matches!(item, protocol::ConversationItem::ToolResult(result)
            if result.control.as_ref().is_some_and(|control| !control.consumed))
        ));
        drop(history);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), before);
        assert_eq!(chat.history_epoch().await.unwrap(), epoch);
        chat.push_item(protocol::ConversationItem::system_reminder(
            "AFTER_DROPPED_OWNER",
        ))
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiting_client_cancelled_before_actor_admission_keeps_question() {
        check_waiting_client_cancel(WaitCancel::BeforeAdmission).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiting_client_cancel_after_accept_records_interruption_before_worker_start() {
        check_waiting_client_cancel(WaitCancel::AfterReceipt).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiting_client_cancel_before_mailbox_preserves_text_and_shutdown_is_silent() {
        check_waiting_client_cancel(WaitCancel::Streaming).await;
        check_waiting_client_cancel(WaitCancel::Shutdown).await;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WaitCancel {
        BeforeAdmission,
        AfterReceipt,
        Streaming,
        Shutdown,
    }

    async fn check_waiting_client_cancel(when: WaitCancel) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("waiting-early-cancel.jsonl");
        let budget = protocol::ContentBudget::new(2048, 8 * 1024 * 1024);
        let chat = chat::ChatStateHandle::spawn_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        let mut question = protocol::ConversationItem::tool_result("call", "waiting");
        if let protocol::ConversationItem::ToolResult(result) = &mut question {
            result.control = Some(protocol::WaitingUserControl {
                version: 1,
                question_id: "q".into(),
                call_id: "call".into(),
                message: "answer?".into(),
                consumed: false,
            });
        }
        chat.push_item(question).await.unwrap();
        let streaming = matches!(when, WaitCancel::Streaming | WaitCancel::Shutdown);
        let (sampler, probe) =
            sampler::scripted_handle(vec![sampler::ScriptedResponse::PrefixGated {
                prefix: vec![
                    sampler::SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "visible".into(),
                    },
                    sampler::SamplingEvent::ReasoningFinished {
                        request_id: String::new(),
                        duration_ms: Some(1),
                    },
                ],
                started: Default::default(),
                release: Default::default(),
                suffix: vec![],
            }]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(tools::AtomicPermission::allow_all()),
            crate::SessionWiring::new(protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "provider",
                "model",
            ))
            .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget)),
        );
        let mut events = handle.subscribe().unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let observed = started.clone();
        let visible = Arc::new(tokio::sync::Notify::new());
        let signal = visible.clone();
        let drain = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if matches!(event, SessionEvent::PromptStarted { .. }) {
                    observed.store(true, Ordering::SeqCst);
                }
                if matches!(event, SessionEvent::TextDelta { .. }) {
                    signal.notify_one();
                }
                events.finish_write();
            }
        });
        let store = chat::ClientContentStore::open(&path).unwrap();
        let staged = store
            .stage(vec![serde_json::json!({"type":"text","text":"answer"})])
            .await
            .unwrap();
        let prepared = store.publish_ready(staged).await.unwrap();
        let meta = protocol::ClientMessageMeta {
            message_id: "early-message".into(),
            content_ref: prepared.content_ref().clone(),
            history_epoch: 0,
        };
        let original_cancel = crate::ClientTurnCancel::default();
        let gate = (when == WaitCancel::AfterReceipt).then(|| {
            chat::arm_writer_pause_for_test(&path, chat::WriterPause::RewriteAfterAdmission)
        });
        if when == WaitCancel::BeforeAdmission {
            original_cancel.cancel();
        }
        let submission =
            crate::ClientSubmission::new(prepared, meta).with_turn_cancel(original_cancel.clone());
        let (accepted, outcome) = handle
            .prompt_client("answer".into(), "answer".into(), submission)
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(5), accepted)
            .await
            .unwrap()
            .unwrap()
            .is_ok());
        if streaming {
            tokio::time::timeout(Duration::from_secs(5), visible.notified())
                .await
                .unwrap();
            // Wake the worker without any actor Cancel command. This is the
            // ordering that can occur before ACP gets to its mailbox send.
            if when == WaitCancel::Shutdown {
                original_cancel.cancel_silent();
            } else {
                original_cancel.cancel();
            }
        }
        if let Some(gate) = gate {
            let paused = tokio::time::timeout(Duration::from_secs(5), gate.wait_entered()).await;
            let (respond_to, ack) = oneshot::channel();
            handle.send(SessionCommand::Cancel {
                drop_queue: false,
                quiet_drop: false,
                respond_to,
            });
            gate.release();
            paused.unwrap();
            tokio::time::timeout(Duration::from_secs(5), ack)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), outcome)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Cancelled
        ));
        let items = chat.items().await.unwrap();
        assert!(items.iter().any(
            |item| matches!(item, protocol::ConversationItem::ToolResult(result)
            if result.control.as_ref().is_some_and(|control| control.consumed == streaming))
        ));
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, protocol::ConversationItem::User(user)
            if user.client_message.as_ref().is_some_and(|meta| meta.message_id == "early-message")))
                .count(),
            1
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, protocol::ConversationItem::TurnAborted(_)))
                .count(),
            usize::from(when != WaitCancel::Shutdown)
        );
        let has_partial = items.iter().any(|item| {
            matches!(item, protocol::ConversationItem::Assistant(a)
                if a.content == "visible" && a.phase == Some(protocol::AssistantPhase::PartialAnswer))
        });
        assert_eq!(has_partial, when == WaitCancel::Streaming);
        drop(items);
        assert_eq!(started.load(Ordering::SeqCst), streaming);
        assert_eq!(probe.submits.load(Ordering::SeqCst), u32::from(streaming));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn task_labels_redact_before_the_event_byte_limit() {
        let raw = format!(
            "build -----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY----- ok",
            "QUJD".repeat(1200)
        );
        assert_eq!(super::task_display_label(&raw), "build [REDACTED] ok");
        let url = format!(
            "build https://u:PRIVATE_MARKER{}@example.test",
            "x".repeat(4300)
        );
        let clean = super::task_display_label(&url);
        assert!(clean.contains("example.test") && !clean.contains("PRIVATE_MARKER"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delayed_task_events_drained_on_turn_end_retain_correlation_turn_id() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("corr.jsonl");
        let chat = chat::ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = sampler::scripted_handle(vec![]);
        let (event_tx, mut event_rx) = super::super::session_event_channel();
        let bridge = Arc::new(tools::ToolBridge::mvp());
        let (task_sink, task_event_rx) = tools::TaskEventSink::channel();
        let (cmd_tx, mailbox) = mpsc::unbounded_channel();
        let (finished_tx, finished_rx) = mpsc::unbounded_channel();
        let turn_ctx = TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat,
            bridge: Arc::clone(&bridge),
            permission: Arc::new(tools::AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "gpt-5",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::new(super::super::RewindState::new(jsonl)),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            test_hooks: TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: TurnCtx::idle_thinking_level(),
            thinking_map: BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "sess-1".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            turn_key: None,
            current_turn_id: TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: Some(super::super::AgentEventCorrelation {
                root_session_id: "root-1".into(),
                parent_session_id: Some("root-1".into()),
                session_id: "sess-1".into(),
                agent_path: "/root/worker".into(),
                turn_id: None,
                tool_call_id: None,
            }),
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: TurnCtx::idle_aux_model(),
            effort_auto: TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let mut actor = SessionActor::new(
            agent::PromptProfile::default(),
            turn_ctx,
            mailbox,
            cmd_tx,
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            SubagentOrigins::default(),
            SessionHub::new(),
            task_event_rx,
        );

        let (prompt_tx, _prompt_rx) = oneshot::channel();
        assert!(actor.start_turn_input(
            "wake-turn-7".into(),
            TurnStart {
                request: TurnRequest::AgentWake {
                    turn_id: "wake-turn-7".into(),
                    origin_message_id: None,
                    execution_permit: None,
                },
                persisted_prompt_index: None,
            },
            prompt_tx,
        ));
        // Abort worker cleanly so it exits quickly without mutating chat; simulate
        // CurrentTurnIdGuard::drop having already cleared current_turn_id before
        // complete_running_turn drains task_event_rx.
        if let Some(run) = actor.running.as_ref() {
            run.worker_abort.abort();
        }
        *actor.turn_ctx.current_turn_id.lock().unwrap() = None;

        task_sink.emit_started(tools::TaskStartEvent {
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: "bg-delayed-1".into(),
            command: "sleep 1".into(),
            description: Some("bg delayed".into()),
            cwd: None,
            started_at_ms: 100,
            tool_call_id: Some("call-bg-9".into()),
            owner_session_id: Some("sess-1".into()),
        });
        task_sink.emit_completed(tools::TaskCompleteEvent {
            id: "bg-delayed-1".into(),
            snapshot: tools::TaskRecordSnapshot {
                provenance: None,
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "bg-delayed-1".into(),
                tool_call_id: Some("call-bg-9".into()),
                owner_session_id: Some("sess-1".into()),
                owner_agent_path: Some("/root/worker".into()),
                command: "sleep 1".into(),
                description: Some("bg delayed".into()),
                cwd: None,
                started_at_ms: 100,
                finished_at_ms: Some(150),
                phase: tools::TaskPhase::Terminal,
                termination: Some(tools::TerminationReason::Exited(0)),
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: tools::LogAvailability::Available,
                output_bytes: 0,
                tail_preview: String::new(),
                delivery: None,
                needs_model_delivery: false,
                origin_branch_active: true,
            },
        });

        // Also start a second task whose TaskStarted arrives during wake-turn-7, then completes after turn ends.
        task_sink.emit_started(tools::TaskStartEvent {
            origin: tools::TaskOrigin::Background,
            detached: true,
            id: "bg-late-complete".into(),
            command: "sleep 2".into(),
            description: None,
            cwd: None,
            started_at_ms: 110,
            tool_call_id: Some("call-bg-10".into()),
            owner_session_id: None,
        });

        let _ = actor
            .handle_turn_finished(TurnFinished {
                key: actor.running.as_ref().unwrap().key.clone(),
                outcome: TurnOutcome::Completed {
                    final_text: "done".into(),
                },
                worker_error: None,
                checkpoint_error: None,
            })
            .await;

        task_sink.emit_completed(tools::TaskCompleteEvent {
            id: "bg-late-complete".into(),
            snapshot: tools::TaskRecordSnapshot {
                provenance: None,
                origin: tools::TaskOrigin::Background,
                detached: true,
                id: "bg-late-complete".into(),
                tool_call_id: Some("call-bg-10".into()),
                owner_session_id: None,
                owner_agent_path: None,
                command: "sleep 2".into(),
                description: None,
                cwd: None,
                started_at_ms: 110,
                finished_at_ms: Some(200),
                phase: tools::TaskPhase::Terminal,
                termination: Some(tools::TerminationReason::Exited(0)),
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: tools::LogAvailability::Available,
                output_bytes: 0,
                tail_preview: String::new(),
                delivery: None,
                needs_model_delivery: false,
                origin_branch_active: true,
            },
        });
        actor.drain_task_events();

        let mut started_corrs = Vec::new();
        let mut completed_corrs = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                SessionEvent::TaskStarted {
                    task_id,
                    correlation,
                    origin,
                    detached,
                    ..
                } => {
                    assert_eq!(origin, tools::TaskOrigin::Background);
                    assert_eq!(detached, task_id == "bg-late-complete");
                    started_corrs.push((task_id, correlation));
                }
                SessionEvent::TaskCompleted {
                    task_id,
                    correlation,
                    ..
                } => completed_corrs.push((task_id, correlation)),
                _ => {}
            }
        }
        assert_eq!(started_corrs.len(), 2);
        assert_eq!(completed_corrs.len(), 2);
        for (task_id, corr) in started_corrs.into_iter().chain(completed_corrs) {
            let corr = corr.unwrap_or_else(|| panic!("missing correlation for {task_id}"));
            assert_eq!(
                corr.turn_id.as_deref(),
                Some("wake-turn-7"),
                "delayed task event for {task_id} must preserve turn_id"
            );
            assert_eq!(corr.root_session_id, "root-1");
            assert_eq!(corr.agent_path, "/root/worker");
        }
    }

    #[tokio::test]
    async fn fail_blocked_queue_and_actor_drop_settle_queued_agent_wake() {
        struct RecordingDrainer {
            finished: Mutex<Vec<(String, TurnOutcome, bool)>>,
        }
        #[async_trait::async_trait]
        impl super::super::AgentInboxDrainer for RecordingDrainer {
            async fn drain_ready(
                &self,
                _for_running_turn: bool,
                _close_if_empty: bool,
                _turn_id: &str,
            ) -> Result<usize, String> {
                Ok(0)
            }
            fn on_sampling_submitted(&self, _message_ids: &[String]) {}
            fn on_turn_finished_and_claim_next(
                &self,
                finished_turn_id: &str,
                outcome: &TurnOutcome,
                allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<super::super::NextAgentTurn> {
                self.finished.lock().unwrap().push((
                    finished_turn_id.to_string(),
                    outcome.clone(),
                    allow_chain,
                ));
                None
            }
        }
        struct PermitDropCounter(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for PermitDropCounter {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("drop_wake.jsonl");
        let chat = chat::ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = sampler::scripted_handle(vec![]);
        let (event_tx, mut event_rx) = super::super::session_event_channel();
        let bridge = Arc::new(tools::ToolBridge::mvp());
        let (_task_sink, task_event_rx) = tools::TaskEventSink::channel();
        let (cmd_tx, mailbox) = mpsc::unbounded_channel();
        let (finished_tx, finished_rx) = mpsc::unbounded_channel();
        let drainer = Arc::new(RecordingDrainer {
            finished: Mutex::new(Vec::new()),
        });
        let permits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mint = || -> Arc<dyn std::any::Any + Send + Sync> {
            permits.fetch_add(1, Ordering::SeqCst);
            Arc::new(PermitDropCounter(Arc::clone(&permits)))
        };

        let turn_ctx = TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat,
            bridge: Arc::clone(&bridge),
            permission: Arc::new(tools::AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "gpt-5",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::new(super::super::RewindState::new(jsonl)),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            test_hooks: TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: TurnCtx::idle_thinking_level(),
            thinking_map: BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-drop".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            turn_key: None,
            current_turn_id: TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: TurnCtx::idle_aux_model(),
            effort_auto: TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let mut actor = SessionActor::new(
            agent::PromptProfile::default(),
            turn_ctx,
            mailbox,
            cmd_tx,
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            SubagentOrigins::default(),
            SessionHub::new(),
            task_event_rx,
        );

        let (tx1, _) = oneshot::channel();
        assert!(actor.enqueue_prompt(
            "wake-blocked".into(),
            TurnRequest::AgentWake {
                turn_id: "wake-blocked".into(),
                origin_message_id: None,
                execution_permit: Some(mint()),
            },
            tx1,
            None,
        ));
        assert!(!actor.hub.parent_input.is_pending());
        assert_eq!(permits.load(Ordering::SeqCst), 1);

        actor.fail_blocked_queue();
        assert_eq!(permits.load(Ordering::SeqCst), 0);

        let (tx2, _) = oneshot::channel();
        assert!(actor.enqueue_prompt(
            "wake-on-drop".into(),
            TurnRequest::AgentWake {
                turn_id: "wake-on-drop".into(),
                origin_message_id: None,
                execution_permit: Some(mint()),
            },
            tx2,
            None,
        ));
        assert_eq!(permits.load(Ordering::SeqCst), 1);
        drop(actor);
        assert_eq!(permits.load(Ordering::SeqCst), 0);

        let calls = drainer.finished.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "wake-blocked");
        assert!(matches!(calls[0].1, TurnOutcome::Error { .. }));
        assert!(!calls[0].2);
        assert_eq!(calls[1].0, "wake-on-drop");
        assert!(matches!(calls[1].1, TurnOutcome::Error { .. }));
        assert!(!calls[1].2);

        let mut ended_ids = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            if let SessionEvent::TurnEnded { prompt_id, .. } = ev {
                ended_ids.push(prompt_id);
            }
        }
        assert_eq!(ended_ids, vec!["wake-blocked", "wake-on-drop"]);
    }

    #[tokio::test]
    async fn local_teardown_done_blocks_new_turns_wakes_and_drains() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("teardown.jsonl");
        let chat = chat::ChatStateHandle::spawn(jsonl.clone(), "sys".into())
            .await
            .unwrap();
        let (sampler, _probe) = sampler::scripted_handle(vec![]);
        let (event_tx, _event_rx) = super::super::session_event_channel();
        let bridge = Arc::new(tools::ToolBridge::mvp());
        let (_task_sink, task_event_rx) = tools::TaskEventSink::channel();
        let (cmd_tx, mailbox) = mpsc::unbounded_channel();
        let (finished_tx, finished_rx) = mpsc::unbounded_channel();
        let turn_ctx = TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat,
            bridge: Arc::clone(&bridge),
            permission: Arc::new(tools::AtomicPermission::deny_by_default()),
            cwd: dir.path().to_path_buf(),
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "gpt-5",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::new(super::super::RewindState::new(jsonl)),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            test_hooks: TurnTestHooks::default(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: TurnCtx::idle_thinking_level(),
            thinking_map: BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-teardown".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: true,
            finish_policy: tools::FinishPolicy::InteractiveRoot,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            turn_key: None,
            current_turn_id: TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: TurnCtx::idle_aux_model(),
            effort_auto: TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let mut actor = SessionActor::new(
            agent::PromptProfile::default(),
            turn_ctx,
            mailbox,
            cmd_tx.clone(),
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            SubagentOrigins::default(),
            SessionHub::new(),
            task_event_rx,
        );
        actor.local_teardown_done = true;

        // Enqueue a pending background completion notice that would trigger synthetic wake if unguarded.
        actor
            .coordinator
            .lock()
            .unwrap()
            .on_task_completed(tools::TaskCompleteEvent {
                id: "t-late".into(),
                snapshot: tools::TaskRecordSnapshot {
                    provenance: None,
                    origin: tools::TaskOrigin::Background,
                    detached: false,
                    id: "t-late".into(),
                    tool_call_id: None,
                    owner_session_id: None,
                    owner_agent_path: None,
                    command: "sleep 1".into(),
                    description: None,
                    cwd: None,
                    started_at_ms: 1,
                    finished_at_ms: Some(2),
                    phase: tools::TaskPhase::Terminal,
                    termination: Some(tools::TerminationReason::Exited(0)),
                    cleanup_unconfirmed: false,
                    output_drain_incomplete: false,
                    log_availability: tools::LogAvailability::Available,
                    output_bytes: 0,
                    tail_preview: String::new(),
                    delivery: None,
                    needs_model_delivery: true,
                    origin_branch_active: true,
                },
            });
        actor.maybe_trigger_synthetic_wake().await;
        assert!(
            actor.running.is_none(),
            "local_teardown_done must block synthetic background wake"
        );

        let task = tokio::spawn(actor.run());
        let (prompt_tx, prompt_rx) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "p-after-teardown".into(),
                text: "hello".into(),
                image_spans: Vec::new(),
                route: super::super::FollowUpRoute::Queue,
                respond_to: prompt_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        let prompt_outcome = tokio::time::timeout(std::time::Duration::from_secs(2), prompt_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prompt_outcome, TurnOutcome::Cancelled);

        let (accept_tx, accept_rx) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(SessionCommand::DrainAgentInbox {
                wake_if_idle: true,
                turn_id: Some("t-late".into()),
                origin_message_id: None,
                execution_permit: None,
                accept: accept_tx,
            })
            .unwrap();
        let drain_res = tokio::time::timeout(std::time::Duration::from_secs(2), accept_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            drain_res.is_err(),
            "local_teardown_done must reject DrainAgentInbox: {drain_res:?}"
        );

        let (shut_tx, shut_rx) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(SessionCommand::ConfirmShutdown {
                respond_to: shut_tx,
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), shut_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(cmd_tx);
        let _ = task.await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_actor_for_test(
        jsonl: std::path::PathBuf,
        cwd: std::path::PathBuf,
        routes: Vec<super::super::RouteSnapshot>,
        route_name: &str,
        origins: SubagentOrigins,
        shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
        rewind_test_hold: Arc<Mutex<Option<super::super::RewindTestHold>>>,
        scripts: Vec<sampler::ScriptedResponse>,
    ) -> (
        SessionActor,
        mpsc::UnboundedSender<SessionCommand>,
        Arc<super::super::RewindState>,
        sampler::ScriptedProbe,
        super::super::SessionEventReceiver,
    ) {
        let rt = tokio::runtime::Handle::current();
        let chat = tokio::task::block_in_place(|| {
            rt.block_on(chat::ChatStateHandle::spawn(jsonl.clone(), "sys".into()))
        })
        .unwrap();
        let (sampler, probe) = sampler::scripted_handle(scripts);
        let (event_tx, event_rx) = super::super::session_event_channel();
        let bridge = Arc::new(tools::ToolBridge::mvp());
        let (_task_sink, task_event_rx) = tools::TaskEventSink::channel();
        let (cmd_tx, mailbox) = mpsc::unbounded_channel();
        let (finished_tx, finished_rx) = mpsc::unbounded_channel();
        let rewind = Arc::new(super::super::RewindState::new(jsonl));
        let turn_ctx = TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(Mutex::new(None)),
            chat,
            bridge: Arc::clone(&bridge),
            permission: Arc::new(tools::AtomicPermission::allow_all()),
            cwd: cwd.clone(),
            provider_scope: protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                route_name,
                "gpt-5",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::clone(&rewind),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            test_hooks: TurnTestHooks {
                rewind_test_hold,
                ..Default::default()
            },
            accepts_images: true,
            routes,
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: route_name.to_string(),
            reasoning: false,
            thinking_level: TurnCtx::idle_thinking_level(),
            thinking_map: BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-test".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: true,
            finish_policy: tools::FinishPolicy::InteractiveRoot,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            turn_key: None,
            current_turn_id: TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            workspace: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: TurnCtx::idle_aux_model(),
            effort_auto: TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        let actor = SessionActor::new(
            agent::PromptProfile::default(),
            turn_ctx,
            mailbox,
            cmd_tx.clone(),
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            origins,
            SessionHub::new(),
            task_event_rx,
        )
        .with_test_hooks(ActorTestHooks {
            shutdown_test_hold,
            ..Default::default()
        });
        (actor, cmd_tx, rewind, probe, event_rx)
    }

    type DiagnosticRow = BTreeMap<String, String>;

    #[derive(Default, Clone)]
    struct DiagnosticCapture(Arc<Mutex<Vec<DiagnosticRow>>>);

    impl tracing::Subscriber for DiagnosticCapture {
        fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
            matches!(
                meta.target(),
                "tandrio::compaction" | "tandrio::catalog" | "tandrio::session" | "tandrio::turn"
            )
        }
        fn register_callsite(
            &self,
            _: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut row = BTreeMap::new();
            event.record(
                &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                    row.insert(
                        field.name().to_owned(),
                        format!("{value:?}").trim_matches('"').to_owned(),
                    );
                },
            );
            self.0.lock().unwrap().push(row);
        }
    }

    #[tokio::test]
    async fn turn_stop_logs_once_per_turn_preserving_outcomes_and_final_evidence() {
        use protocol::{ConversationResponse, StopReason};
        use sampler::{SamplingError, SamplingEvent, ScriptedResponse};

        let completed = |mut response: ConversationResponse, stop_reason| {
            response.stop_reason = stop_reason;
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response,
            }])
        };
        let answer = || ConversationResponse::assistant("private answer", vec![]);
        let mut scripts = vec![
            completed(answer(), Some(StopReason::Stop)),
            completed(answer(), None),
            completed(ConversationResponse::default(), None),
        ];
        for _ in 0..=super::super::turn::MAX_PAUSED_TURN_CONTINUATIONS {
            scripts.push(completed(answer(), Some(StopReason::PauseTurn)));
        }
        scripts.push(completed(answer(), Some(StopReason::PauseTurn)));
        scripts.push(completed(answer(), None));
        scripts.push(completed(
            ConversationResponse::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "tool".into(),
                    name: "write_file".into(),
                    arguments: r#"{"file_path":"denied","content":"private tool data"}"#.into(),
                }],
            ),
            Some(StopReason::ToolCalls),
        ));
        scripts.push(completed(answer(), Some(StopReason::MaxTokens)));
        scripts.push(ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ProviderRefusal {
                message: "private refusal".into(),
            },
        }]));
        scripts.push(ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::Transport {
                message: "private provider error".into(),
            },
        }]));
        let capture = DiagnosticCapture::default();
        // Keep two dispatchers live so a parallel test registering TURN_STOP
        // first cannot cache its own disabled subscriber for this test.
        let _registrar = tracing::Dispatch::new(capture.clone());
        let _guard = tracing::subscriber::set_default(capture.clone());
        tracing::callsite::rebuild_interest_cache();
        let dir = tempfile::tempdir().unwrap();
        let chat = chat::ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let expected_submits = scripts.len();
        let (sampler, probe) = sampler::scripted_handle(scripts);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_owned(),
            sampler,
            chat,
            Arc::new(tools::AtomicPermission::deny_by_default()),
            crate::SessionWiring::new(protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "gpt-5",
            )),
        );
        let mut events = handle.subscribe().unwrap();
        for (id, reason, outcome) in [
            ("ok", "normal", "completed"),
            ("missing", "unknown", "completed"),
            ("empty", "unknown", "empty"),
            ("capped", "limit", "completed"),
            ("continued", "unknown", "completed"),
            ("denied", "interrupted", "permission_denied"),
            ("tokens", "limit", "completed"),
            ("refused", "guardrail", "error"),
            ("transport", "failure", "error"),
            ("panic", "crash", "error"),
        ] {
            let (respond_to, rx) = oneshot::channel();
            handle.send(SessionCommand::Prompt {
                prompt_id: id.into(),
                text: if id == "panic" {
                    "__panic__"
                } else {
                    "private prompt"
                }
                .into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to,
                accepted_to: None,
                client_submission: None,
            });
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                .await
                .unwrap()
                .unwrap();
            match outcome {
                "completed" => assert_eq!(
                    result,
                    TurnOutcome::Completed {
                        final_text: "private answer".into()
                    }
                ),
                "empty" => assert_eq!(result, TurnOutcome::Empty),
                "permission_denied" => assert_eq!(result, TurnOutcome::PermissionDenied),
                _ => assert!(matches!(result, TurnOutcome::Error { .. })),
            }
            let mut causes = Vec::new();
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                    .await
                    .unwrap()
                    .unwrap()
                {
                    SessionEvent::Stopped { cause, .. } => causes.push(cause),
                    SessionEvent::TurnEnded { outcome, .. } => {
                        assert_eq!(outcome, result);
                        break;
                    }
                    _ => {}
                }
            }
            let rows = capture.0.lock().unwrap();
            let records = rows
                .iter()
                .filter(|row| {
                    row.get("kind").is_some_and(|kind| kind == "TURN_STOP")
                        && row.get("turn_id").is_some_and(|turn| turn == id)
                })
                .collect::<Vec<_>>();
            assert_eq!(records.len(), 1, "{id}: {rows:?}");
            let row = records[0];
            assert_eq!(row["reason"], reason, "{id}");
            assert_eq!(row["outcome"], outcome);
            assert_eq!(
                row["needs_investigation"],
                (!matches!(reason, "normal" | "interrupted")).to_string()
            );
            assert!(row["elapsed_ms"].parse::<u64>().is_ok());
            assert!(!format!("{row:?}").contains("private"));
            assert_eq!(causes.len(), 1);
            match id {
                "missing" | "continued" | "empty" => {
                    assert_eq!(causes[0], StopCause::Unknown);
                    assert!(!row.contains_key("stop_reason"));
                }
                "capped" => {
                    assert_eq!(row["stop_reason"], "pause_turn");
                    assert_eq!(causes[0], StopCause::Normal);
                }
                "tokens" => assert_eq!(causes[0], StopCause::TokenLimit),
                "refused" => assert_eq!(causes[0], StopCause::ProviderRefusal),
                "panic" | "transport" => assert_eq!(causes[0], StopCause::Error),
                _ => assert_eq!(causes[0], StopCause::Normal),
            }
        }
        assert_eq!(
            probe.submits.load(Ordering::SeqCst) as usize,
            expected_submits
        );
        assert!(!dir.path().join("denied").exists());
        handle.assert_clean_retirement().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_before_worker_start_marks_only_persisted_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let (actor, _tx, _, probe, _events) = build_actor_for_test(
            dir.path().join("cancel.jsonl"),
            dir.path().to_owned(),
            vec![],
            "test",
            SubagentOrigins::default(),
            Default::default(),
            Default::default(),
            vec![],
        );
        let chat = &actor.turn_ctx.chat;
        let index = chat.reserve_prompt_index().await.unwrap();
        let mut item = protocol::ConversationItem::user("accepted");
        if let protocol::ConversationItem::User(user) = &mut item {
            user.prompt_index = Some(index);
        }
        chat.push_item(item).await.unwrap();
        for persisted_prompt_index in [None, Some(index)] {
            let (start_tx, start_rx) = oneshot::channel();
            let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
            let cancel = TurnCancel::from(CancellationToken::new());
            cancel.record_policy.mark_record_aborted();
            cancel.turn.cancel();
            let (supervisor, _) = spawn_turn_supervisor(
                TurnKey {
                    prompt_id: "early".into(),
                    generation: 1,
                },
                TurnStart {
                    request: TurnRequest::Prompt {
                        text: "accepted".into(),
                        image_spans: vec![],
                        mention_source: MentionSource::Prompt,
                    },
                    persisted_prompt_index,
                },
                cancel,
                finished_tx,
                actor.turn_ctx.clone(),
                start_rx,
                None,
            );
            start_tx.send(()).unwrap();
            supervisor.await.unwrap();
            assert_eq!(
                finished_rx.recv().await.unwrap().outcome,
                TurnOutcome::Cancelled
            );
            let items = chat.items().await.unwrap();
            assert_eq!(
                items
                    .iter()
                    .filter(|i| matches!(i, protocol::ConversationItem::TurnAborted(_)))
                    .count(),
                usize::from(persisted_prompt_index.is_some())
            );
        }
        assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compaction_diagnostics_link_requests_and_terminal_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let summary = format!("private-summary {}", sampler::scripted::summary_body(784));
        let (mut actor, _tx, _, probe, _events) = build_actor_for_test(
            dir.path().join("compact.jsonl"),
            dir.path().to_owned(),
            vec![],
            "test",
            SubagentOrigins::default(),
            Default::default(),
            Default::default(),
            vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(summary, vec![]),
                },
            ])],
        );
        actor.turn_ctx.executor_session_id = "compact-diagnostic-test".into();
        let capture = DiagnosticCapture::default();
        let _guard = tracing::subscriber::set_default(capture.clone());
        let ctx = &actor.turn_ctx;
        *ctx.change_turn.lock().unwrap() = "expired-index".into();
        let tools = ctx.bridge.snapshot();
        let omitted = AtomicBool::new(false);
        let cancel = CancellationToken::new();
        let run = |trigger| {
            compact_chat(
                ctx,
                &cancel,
                Some("private-focus"),
                &tools,
                "",
                &omitted,
                None,
                trigger,
            )
        };
        assert!(matches!(
            run(CompactReason::Manual).await,
            Ok(CompactOutcome::NothingToCompact)
        ));
        ctx.chat
            .push_user_message("private-history".into())
            .await
            .unwrap();
        ctx.chat
            .push_assistant(protocol::AssistantItem {
                content: "private-answer".into(),
                tool_calls: vec![],
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            })
            .await
            .unwrap();
        super::super::compact::script_compaction_notify_faults(
            &ctx.executor_session_id,
            vec![Some(super::super::compact::CompactionNotifyFault::Closed)],
        );
        assert!(matches!(
            run(CompactReason::Manual).await,
            Ok(CompactOutcome::Failed { .. })
        ));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            compact_chat(
                ctx,
                &cancelled,
                None,
                &tools,
                "",
                &omitted,
                None,
                CompactReason::Auto
            )
            .await,
            Ok(CompactOutcome::Cancelled)
        ));
        let initial = ctx.events.history_epoch();
        assert!(matches!(
            run(CompactReason::Hard).await,
            Ok(CompactOutcome::Compacted { .. })
        ));
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 1);
        let trace = requests[0].trace_context().unwrap();
        assert_eq!(trace.request_kind, "compaction");
        assert_eq!(trace.session_id, ctx.executor_session_id);
        assert_eq!(trace.history_epoch, Some(initial));
        let rows = capture.0.lock().unwrap();
        assert!(!format!("{rows:?}").contains("private-"));
        let find = |kind: &str| rows.iter().find(|r| r["kind"] == kind).unwrap();
        assert_eq!(find("compaction_skipped")["trigger"], "manual");
        assert!(!find("compaction_skipped").contains_key("turn_id"));
        assert!(!find("compaction_failed").contains_key("turn_id"));
        assert_eq!(find("compaction_failed")["stage"], "start_notification");
        assert_eq!(find("compaction_cancelled")["trigger"], "auto");
        let request = find("compaction_request");
        let completed = find("compaction_completed");
        assert_eq!(completed["trigger"], "hard");
        assert_eq!(completed["compaction_id"], request["compaction_id"]);
        assert_ne!(completed["previous_epoch"], completed["current_epoch"]);
        assert!(completed.contains_key("elapsed_ms"));
        assert!(completed.contains_key("before_tokens") && completed.contains_key("after_tokens"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_diagnostics_exclude_names_errors_and_stale_publications() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, _tx, _, _, _events) = build_actor_for_test(
            dir.path().join("catalog.jsonl"),
            dir.path().to_owned(),
            vec![],
            "test",
            SubagentOrigins::default(),
            Default::default(),
            Default::default(),
            vec![],
        );
        let capture = DiagnosticCapture::default();
        let _guard = tracing::subscriber::set_default(capture.clone());
        let previous = actor.turn_ctx.provider_scope.clone();
        actor.trace_route_change(&previous, false, "selection");
        actor.turn_ctx.provider_scope.model = "private-model".into();
        actor.trace_route_change(&previous, false, "selection");
        let ctx = &actor.turn_ctx;
        let catalog = SkillCatalog::from_error(skills::SkillError::Io("private-skill".into()));
        super::super::reload::publish_skills_catalog_and_commands(ctx, Arc::new(catalog), None)
            .unwrap();
        let snapshot = mcp::McpRuntimeSnapshot {
            generation: 3,
            registrations: vec![],
            statuses: BTreeMap::from([("private-server".into(), mcp::McpServerStatus::Failed)]),
            last_errors: BTreeMap::from([("private-server".into(), "private-error".into())]),
        };
        for snap in [snapshot.clone(), snapshot] {
            ctx.extensions
                .publish_mcp_snapshot(&ctx.bridge, snap, Some("sess-test"), "reload");
        }
        let rows = capture.0.lock().unwrap();
        assert!(!format!("{rows:?}").contains("private-"));
        let kinds: Vec<_> = rows.iter().map(|row| row["kind"].as_str()).collect();
        assert_eq!(
            kinds,
            [
                "model_switched",
                "skills_catalog_refreshed",
                "mcp_catalog_refreshed"
            ]
        );
        assert_eq!(rows[0]["model_changed"], "true");
        assert_eq!(
            rows[1]["generation"],
            ctx.extensions.skills_published().to_string()
        );
        assert_eq!(rows[2]["generation"], "3");
        assert_eq!(rows[2]["server_count"], "1");
        assert_eq!(rows[2]["tool_count"], "0");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn answer_fork_snapshot_merges_catalog_provider_origins() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("fork-origins.jsonl");
        let p1_origin = crate::ProviderOrigin {
            config_ref: crate::ConfigRef {
                source: crate::ConfigSourceRef::Ephemeral,
                selector: "p1".into(),
                revision: "rev-1".into(),
            },
            credential_refs: Vec::new(),
        };
        let p2_origin = crate::ProviderOrigin {
            config_ref: crate::ConfigRef {
                source: crate::ConfigSourceRef::Ephemeral,
                selector: "p2".into(),
                revision: "rev-2".into(),
            },
            credential_refs: Vec::new(),
        };
        let mut initial_origins = SubagentOrigins::default();
        initial_origins
            .providers
            .insert("p1".into(), p1_origin.clone());
        let (actor, cmd_tx, _, _, _ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            initial_origins,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![],
        );
        let task = tokio::spawn(actor.run());

        let mut catalog_providers = BTreeMap::new();
        catalog_providers.insert("p1".into(), p1_origin.clone());
        catalog_providers.insert("p2".into(), p2_origin.clone());
        let (rep_tx, rep_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::ReplaceRoutes {
                routes: Vec::new(),
                default_thinking_level: protocol::ThinkingLevel::Medium,
                origins: Some(super::super::RouteCatalogOrigins {
                    prompt_cache_enabled: None,
                    providers: catalog_providers,
                    startup: None,
                    live: Arc::new(Mutex::new(None)),
                    bind_active: None,
                }),
                respond_to: rep_tx,
            })
            .unwrap();
        rep_rx.await.unwrap().unwrap();

        let (snap_tx, snap_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SnapshotForFork {
                respond_to: snap_tx,
            })
            .unwrap();
        let snap = snap_rx.await.unwrap().unwrap();
        assert_eq!(snap.origins.providers.get("p1"), Some(&p1_origin));
        assert_eq!(snap.origins.providers.get("p2"), Some(&p2_origin));

        let (shut_tx, shut_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::ConfirmShutdown {
                respond_to: shut_tx,
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), shut_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(cmd_tx);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_clean_shutdown_during_rewind_keeps_actor_alive_and_rejects_pending_efforts() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("rewind-shutdown.jsonl");
        let rewind_started = Arc::new(tokio::sync::Notify::new());
        let rewind_release = Arc::new(tokio::sync::Notify::new());
        let rewind_hold = Arc::new(Mutex::new(Some(super::super::RewindTestHold {
            started: Arc::clone(&rewind_started),
            release: Arc::clone(&rewind_release),
        })));
        let shut_started = Arc::new(tokio::sync::Notify::new());
        let shut_release = Arc::new(tokio::sync::Notify::new());
        let shutdown_hold_slot = Arc::new(Mutex::new(Some(ShutdownTestHold {
            started: Arc::clone(&shut_started),
            release: Arc::clone(&shut_release),
            fail_with: Some("injected shutdown failure".into()),
        })));
        let (actor, cmd_tx, _, _, _ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::clone(&shutdown_hold_slot),
            rewind_hold,
            vec![],
        );
        let task = tokio::spawn(actor.run());

        let (rw_tx, rw_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Rewind {
                target: Some(99),
                respond_to: rw_tx,
            })
            .unwrap();
        rewind_started.notified().await;

        let (eff_tx, eff_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SetEffort {
                level: protocol::ThinkingLevel::High,
                respond_to: eff_tx,
            })
            .unwrap();
        let (ping_tx, ping_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SnapshotForSubagent {
                respond_to: ping_tx,
            })
            .unwrap();
        let _ = ping_rx.await.unwrap();

        let (shut_tx, shut_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::ConfirmShutdown {
                respond_to: shut_tx,
            })
            .unwrap();
        // Give poll_rewind's select! loop a moment to receive ConfirmShutdown before releasing rewind_hold.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        rewind_release.notify_waiters();
        shut_started.notified().await;
        *shutdown_hold_slot.lock().unwrap() = None;
        shut_release.notify_waiters();

        let _ = rw_rx.await.unwrap();
        let eff_res = eff_rx.await.unwrap();
        assert!(
            eff_res.is_err(),
            "pending SetEffort must fail with shutdown error: {eff_res:?}"
        );
        let shut_res = shut_rx.await.unwrap();
        assert!(shut_res.is_err(), "expected injected shutdown failure");

        let (alive_tx, alive_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SnapshotForSubagent {
                respond_to: alive_tx,
            })
            .unwrap();
        let alive_res = tokio::time::timeout(std::time::Duration::from_secs(2), alive_rx)
            .await
            .expect("actor must stay alive and answer mailbox when shutdown_session is non-clean")
            .unwrap();
        assert_eq!(alive_res.err().as_deref(), Some("session shut down"));
        assert!(!task.is_finished());

        task.abort();
        let _ = task.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_turn_input_taints_rewind_synchronously_when_open_agents() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("sync-taint.jsonl");
        let (mut actor, _cmd_tx, rewind, _probe, _ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![],
        );
        rewind.set_open_agents_probe(Arc::new(|| true));
        actor.turn_ctx.rewind.begin_prompt(1);
        let (tx, _rx) = oneshot::channel();
        let started = actor.start_turn_input(
            "p-1".into(),
            super::TurnStart {
                request: super::TurnRequest::Prompt {
                    text: "hello".into(),
                    image_spans: Vec::new(),
                    mention_source: MentionSource::Prompt,
                },
                persisted_prompt_index: Some(1),
            },
            tx,
        );
        assert!(started);
        assert!(
            rewind.range_has_subagent(&[], 1),
            "start_turn_input must taint rewind synchronously when agents_are_open()"
        );
        actor.shutdown_session().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admit_subagent_prompt_idle_flushes_agent_inbox_before_persisting_user() {
        struct RecordingDrainer(chat::ChatStateHandle);

        #[async_trait::async_trait]
        impl super::super::AgentInboxDrainer for RecordingDrainer {
            async fn drain_ready(
                &self,
                _for_running_turn: bool,
                _close_if_empty: bool,
                _turn_id: &str,
            ) -> Result<usize, String> {
                self.0
                    .append_agent_message(protocol::AgentMessageDraft {
                        message_id: "pending-note-1".into(),
                        sender_session_id: "child-1".into(),
                        sender_path: "/root/c1".into(),
                        recipient_session_id: "root".into(),
                        recipient_path: "/root".into(),
                        kind: protocol::AgentMessageKind::TurnResult,
                        turn_id: Some("t-c1".into()),
                        status: Some(protocol::AgentTurnStatus::Completed),
                        body: "arrived before user prompt".into(),
                        background_tasks: None,
                        truncated: false,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(1)
            }

            fn on_sampling_submitted(&self, _message_ids: &[String]) {}

            fn on_turn_finished_and_claim_next(
                &self,
                _finished_turn_id: &str,
                _outcome: &super::TurnOutcome,
                _allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<super::super::NextAgentTurn> {
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("idle-flush.jsonl");
        let (mut actor, _cmd_tx, _rewind, _probe, _ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("ok", vec![]),
                },
            ])],
        );
        actor.turn_ctx.inbox_drainer =
            Some(Arc::new(RecordingDrainer(actor.turn_ctx.chat.clone())));

        let (acc_tx, acc_rx) = oneshot::channel();
        let (res_tx, _res_rx) = oneshot::channel();
        actor
            .admit_subagent_prompt(
                "u-idle".into(),
                super::TurnRequest::Prompt {
                    text: "new user prompt".into(),
                    image_spans: Vec::new(),
                    mention_source: MentionSource::Prompt,
                },
                super::FollowUpRoute::Queue,
                acc_tx,
                res_tx,
                true,
            )
            .await;
        assert_eq!(acc_rx.await.unwrap().as_deref(), Ok("u-idle"));

        let items = actor.turn_ctx.chat.items().await.unwrap();
        let note_pos = items
            .iter()
            .position(|i| matches!(i, protocol::ConversationItem::AgentMessage(m) if m.message_id == "pending-note-1"))
            .expect("flushed agent message");
        let user_pos = items
            .iter()
            .position(|i| matches!(i, protocol::ConversationItem::User(u) if u.content == "new user prompt"))
            .expect("persisted user prompt");
        assert!(
            note_pos < user_pos,
            "idle inbox note ({note_pos}) must persist before new UserItem ({user_pos}): {items:?}"
        );
        actor.shutdown_session().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admit_subagent_prompt_idle_propagates_flush_idle_agent_inbox_error() {
        struct FailingDrainer;

        #[async_trait::async_trait]
        impl super::super::AgentInboxDrainer for FailingDrainer {
            async fn drain_ready(
                &self,
                _for_running_turn: bool,
                _close_if_empty: bool,
                _turn_id: &str,
            ) -> Result<usize, String> {
                Err("transient inbox flush failure".into())
            }

            fn on_sampling_submitted(&self, _message_ids: &[String]) {}

            fn on_turn_finished_and_claim_next(
                &self,
                _finished_turn_id: &str,
                _outcome: &super::TurnOutcome,
                _allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<super::super::NextAgentTurn> {
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("idle-flush-err.jsonl");
        let (mut actor, _cmd_tx, _rewind, _probe, _ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![],
        );
        actor.turn_ctx.inbox_drainer = Some(Arc::new(FailingDrainer));
        let (acc_tx, acc_rx) = oneshot::channel();
        let (res_tx, res_rx) = oneshot::channel();
        actor
            .admit_subagent_prompt(
                "u-idle-err".into(),
                super::TurnRequest::Prompt {
                    text: "must not persist".into(),
                    image_spans: Vec::new(),
                    mention_source: MentionSource::Prompt,
                },
                super::FollowUpRoute::Queue,
                acc_tx,
                res_tx,
                true,
            )
            .await;
        assert_eq!(
            acc_rx.await.unwrap().unwrap_err(),
            "transient inbox flush failure"
        );
        assert_eq!(
            res_rx.await.unwrap(),
            super::TurnOutcome::Error {
                message: "transient inbox flush failure".into()
            }
        );
        let items = actor.turn_ctx.chat.items().await.unwrap();
        assert!(
            !items.iter().any(|i| matches!(i, protocol::ConversationItem::User(u) if u.content == "must not persist")),
            "failed idle inbox flush must fail before persisting UserItem"
        );
        actor.shutdown_session().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_resources_reload_returns_busy_during_waiting_user_and_foreign_local_hold() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("reload-busy.jsonl");
        let (mut actor, _cmd_tx, _rewind, _probe, _ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![],
        );

        actor.waiting_user = true;
        let (tx1, rx1) = oneshot::channel();
        actor.run_resources_reload(None, tx1);
        assert_eq!(rx1.await.unwrap().unwrap_err(), super::EXTENSION_BUSY);
        actor.waiting_user = false;

        actor.local_hold = Some("other-prompt".into());
        let (tx2, rx2) = oneshot::channel();
        actor.run_resources_reload(None, tx2);
        assert_eq!(rx2.await.unwrap().unwrap_err(), super::EXTENSION_BUSY);

        let (tx3, rx3) = oneshot::channel();
        actor.run_resources_reload(Some("different-prompt".into()), tx3);
        assert_eq!(rx3.await.unwrap().unwrap_err(), super::EXTENSION_BUSY);

        let (tx4, mut rx4) = oneshot::channel();
        actor.run_resources_reload(Some("other-prompt".into()), tx4);
        assert!(
            actor.has_reload_in_flight(),
            "matching local_prompt_id must admit reload instead of rejecting as busy"
        );
        assert!(matches!(
            rx4.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        actor.cancel_resources_reload(false);
        actor.local_hold = None;

        actor.shutdown_session().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_resources_reload_guards_cancelled_or_stale_local_hold_and_keep_queue() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("reload-cancel-queue.jsonl");
        let (mut actor, _cmd_tx, _rewind, _probe, _ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![],
        );

        // 1. Stale `local_prompt_id` when `local_hold` is already released (`None`) must reject.
        let (tx_stale, rx_stale) = oneshot::channel();
        actor.run_resources_reload(Some("p1".into()), tx_stale);
        assert_eq!(rx_stale.await.unwrap().unwrap_err(), super::EXTENSION_BUSY);

        // 2. Cancelled `LocalFinish::Pending` must return `cancelled` without admitting reload.
        let local_cancel = CancellationToken::new();
        local_cancel.cancel();
        actor.local_hold = Some("p1".into());
        actor.local_finish = Some(super::LocalFinish::Pending(local_cancel));
        let (tx_pre_cancel, rx_pre_cancel) = oneshot::channel();
        actor.run_resources_reload(Some("p1".into()), tx_pre_cancel);
        assert_eq!(rx_pre_cancel.await.unwrap().unwrap_err(), "cancelled");
        assert!(!actor.has_reload_in_flight());

        // 3. Active `local_cancel` child token propagates cancellation to in-flight reload.
        let active_cancel = CancellationToken::new();
        actor.local_finish = Some(super::LocalFinish::Pending(active_cancel.clone()));
        let (tx_child, _rx_child) = oneshot::channel();
        actor.run_resources_reload(Some("p1".into()), tx_child);
        assert!(actor.has_reload_in_flight());
        active_cancel.cancel();
        assert!(
            actor
                .resources_reload
                .as_ref()
                .expect("in-flight reload")
                .cancel
                .is_cancelled(),
            "cancelling local_cancel must cancel in-flight resources_reload"
        );
        actor.resources_reload = None;
        actor.local_hold = None;
        actor.local_finish = None;

        // 4. `cancel_resources_reload(true)` (keep_queue) must not auto-start queued prompt
        // when `resume_queue_after_cancel == false`.
        actor.turn_ctx.resume_queue_after_cancel = false;
        let (r_tx, r_rx) = oneshot::channel();
        actor.run_resources_reload(None, r_tx);
        let op_id = actor
            .resources_reload
            .as_ref()
            .expect("in-flight reload")
            .operation_id
            .clone();
        let (q_tx, mut q_rx) = oneshot::channel();
        actor.queued.push_back(QueuedPrompt {
            prompt_id: "q1".into(),
            request: TurnRequest::Prompt {
                text: "queued".into(),
                image_spans: Vec::new(),
                mention_source: MentionSource::Prompt,
            },
            respond_to: q_tx,
            inject_target: None,
            lease_id: None,
            client_submission: None,
            accepted_to: None,
            persisted_prompt_index: None,
            local_only: false,
            release_to_turn: false,
            execution_permit: None,
            strict_steer: false,
            skill: None,
            is_approval_guidance: false,
        });
        let epoch = actor.epoch;
        actor.cancel_resources_reload(true);
        actor
            .apply_resources_reload_completed(
                op_id,
                epoch,
                Err("cancelled".into()),
                Err("cancelled".into()),
            )
            .await;
        assert_eq!(r_rx.await.unwrap().unwrap_err(), "cancelled");
        assert!(
            actor.running.is_none(),
            "keep_queue cancel must not start queued turn"
        );
        assert_eq!(actor.queued.len(), 1);
        assert!(q_rx.try_recv().is_err());

        actor.shutdown_session().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_turn_with_expected_turn_id_ignores_mismatched_newer_turn() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turn-bound-cancel.jsonl");
        let chat = chat::ChatStateHandle::spawn(path, "system".into())
            .await
            .unwrap();
        let t2_started = Arc::new(tokio::sync::Notify::new());
        let t2_release = Arc::new(tokio::sync::Notify::new());
        let (sampler, _probe) = sampler::scripted_handle(vec![
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("turn1 done", vec![]),
            }]),
            sampler::ScriptedResponse::Gated {
                started: Arc::clone(&t2_started),
                release: Arc::clone(&t2_release),
                events: vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("turn2 done", vec![]),
                }],
            },
        ]);
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(tools::AtomicPermission::allow_all()),
            crate::SessionWiring::new(protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "provider",
                "model",
            )),
        );

        let (t1_tx, t1_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "turn-1".into(),
            text: "first".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to: t1_tx,
            accepted_to: None,
            client_submission: None,
        });
        let t1_outcome = tokio::time::timeout(Duration::from_secs(5), t1_rx)
            .await
            .expect("turn-1 timeout")
            .unwrap();
        assert!(matches!(t1_outcome, super::TurnOutcome::Completed { .. }));

        let (t2_tx, mut t2_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "turn-2".into(),
            text: "second".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to: t2_tx,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(Duration::from_secs(5), t2_started.notified())
            .await
            .expect("turn-2 did not start in time");

        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle.send(SessionCommand::CancelTurn {
            expected_turn_id: Some("turn-1".into()),
            respond_to: cancel_tx,
        });
        let cancel_outcome = tokio::time::timeout(Duration::from_secs(5), cancel_rx)
            .await
            .expect("cancel_turn timeout")
            .unwrap();
        assert_eq!(cancel_outcome, tools::HostCancelOutcome::StaleOrIdle);

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            t2_rx.try_recv().is_err(),
            "turn-2 must still be running after stale expected_turn_id cancel"
        );

        t2_release.notify_waiters();
        let t2_outcome = tokio::time::timeout(Duration::from_secs(5), t2_rx)
            .await
            .expect("turn-2 completion timeout")
            .unwrap();
        assert!(matches!(t2_outcome, super::TurnOutcome::Completed { .. }));

        let _ = tokio::time::timeout(Duration::from_secs(5), handle.shutdown()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.shutdown_history()).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admit_subagent_user_prompt_budget_failure_in_queued_notice_rejects_before_accept_and_cleans_up(
    ) {
        struct CountingDrainer(Arc<Mutex<Vec<String>>>);

        #[async_trait::async_trait]
        impl super::super::AgentInboxDrainer for CountingDrainer {
            async fn drain_ready(
                &self,
                _for_running_turn: bool,
                _close_if_empty: bool,
                _turn_id: &str,
            ) -> Result<usize, String> {
                Ok(0)
            }

            fn on_sampling_submitted(&self, _message_ids: &[String]) {}

            fn on_turn_finished_and_claim_next(
                &self,
                finished_turn_id: &str,
                _outcome: &super::TurnOutcome,
                _allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<super::super::NextAgentTurn> {
                self.0.lock().unwrap().push(finished_turn_id.to_string());
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("queued-budget-fail.jsonl");
        let t1_started = Arc::new(tokio::sync::Notify::new());
        let t1_release = Arc::new(tokio::sync::Notify::new());
        let (mut actor, _cmd_tx, _rewind, _probe, mut ev_rx) = build_actor_for_test(
            jsonl,
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![sampler::ScriptedResponse::Gated {
                started: Arc::clone(&t1_started),
                release: Arc::clone(&t1_release),
                events: vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("t1 done", vec![]),
                }],
            }],
        );
        let budget = protocol::ContentBudget::new(128, 512 * 1024);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |event, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: if matches!(event, SessionEvent::PromptQueued { .. }) {
                    2 * 1024 * 1024
                } else {
                    0
                },
                retained_growth: 0,
            }
        })
        .unwrap();
        let (tx, rx) = super::super::session_event_channel();
        actor.turn_ctx.events = tx.with_policy(
            super::super::EventDeliveryPolicy::ReliablePrepared(budget, admission),
        );
        drop(ev_rx);
        ev_rx = rx;
        let saw_prompt_queued = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_queued_flag = Arc::clone(&saw_prompt_queued);
        let drain_task = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if matches!(ev, SessionEvent::PromptQueued { .. }) {
                    saw_queued_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                ev_rx.finish_write();
            }
        });

        let finished_calls = Arc::new(Mutex::new(Vec::new()));
        actor.turn_ctx.inbox_drainer = Some(Arc::new(CountingDrainer(Arc::clone(&finished_calls))));

        // Start a running turn so sampler_gate_closed() == true (StartIdle enters enqueue path)
        // and admit_steer_target() is active for StrictSteer.
        let (acc1_tx, acc1_rx) = oneshot::channel();
        let (res1_tx, _res1_rx) = oneshot::channel();
        actor
            .admit_subagent_user_prompt(
                "t1".into(),
                "turn 1".into(),
                vec![],
                None,
                None,
                false,
                Some(Arc::new(())),
                acc1_tx,
                res1_tx,
                true,
            )
            .await;
        assert_eq!(acc1_rx.await.unwrap().as_deref(), Ok("t1"));
        assert!(actor.running.is_some());

        // 1. StrictSteer must skip publish_queued_notice and succeed without emitting PromptQueued.
        let (acc_steer_tx, acc_steer_rx) = oneshot::channel();
        let (res_steer_tx, _res_steer_rx) = oneshot::channel();
        actor
            .admit_subagent_user_prompt(
                "steer-ok".into(),
                "steer while running".into(),
                vec![],
                None,
                Some("t1".into()),
                true,
                None,
                acc_steer_tx,
                res_steer_tx,
                false,
            )
            .await;
        assert_eq!(
            acc_steer_rx.await.unwrap().as_deref(),
            Ok("t1"),
            "StrictSteer must bypass PromptQueued budget reservation and succeed"
        );
        assert!(
            actor.queued.iter().any(|row| row.prompt_id == "steer-ok"),
            "StrictSteer payload must be retained in actor.queued instead of dropped on PromptQueued budget"
        );
        assert!(
            !saw_prompt_queued.load(std::sync::atomic::Ordering::SeqCst),
            "StrictSteer must not emit PromptQueued"
        );

        // 2. Non-strict submit entering enqueue path while sampler_gate_closed() must reserve
        // PromptQueued budget BEFORE sending Ok on accept_tx (must reject here instead of swallowing).
        let (acc_fail_tx, acc_fail_rx) = oneshot::channel();
        let (res_fail_tx, res_fail_rx) = oneshot::channel();
        actor
            .admit_subagent_user_prompt(
                "u-queued-budget".into(),
                "queued prompt fails budget".into(),
                vec![],
                None,
                None,
                false,
                Some(Arc::new(())),
                acc_fail_tx,
                res_fail_tx,
                true,
            )
            .await;
        assert_eq!(
            acc_fail_rx.await.unwrap().unwrap_err(),
            "content budget exceeded",
            "queued budget exceedance must reject accept before Ok instead of silently dropping"
        );
        assert_eq!(
            res_fail_rx.await.unwrap(),
            TurnOutcome::Error {
                message: "content budget exceeded".into()
            }
        );

        // 3. Direct enqueue_prompt_with_opts failure with host execution_permit must notify
        // unspawned admitted turn end so TreeState never leaks Running.
        let q_prep = actor
            .prepare_queue_change(
                Some((
                    "u-direct-fail",
                    &TurnRequest::Prompt {
                        text: "direct".into(),
                        image_spans: Vec::new(),
                        mention_source: MentionSource::Prompt,
                    },
                    false,
                    false,
                )),
                false,
            )
            .unwrap();
        let q_comp = actor
            .turn_ctx
            .events
            .prepare_completion("u-direct-fail")
            .unwrap();
        actor.commit_queue_change(q_prep);
        q_comp.commit();
        let (direct_tx, direct_rx) = oneshot::channel();
        let enqueued = actor.enqueue_prompt_with_opts(
            "u-direct-fail".into(),
            TurnRequest::Prompt {
                text: "direct".into(),
                image_spans: Vec::new(),
                mention_source: MentionSource::Prompt,
            },
            direct_tx,
            None,
            false,
            super::SubagentTurnOpts {
                execution_permit: Some(Arc::new(())),
                skill: None,
            },
        );
        assert!(!enqueued);
        assert_eq!(
            direct_rx.await.unwrap(),
            TurnOutcome::Error {
                message: "content budget exceeded".into()
            }
        );
        assert!(
            finished_calls.lock().unwrap().iter().any(|id| id == "u-direct-fail"),
            "enqueue_prompt_with_opts failure with execution_permit must call notify_unspawned_admitted_turn_end"
        );

        actor.shutdown_session().await;
        drop(drain_task);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn strict_steer_payload_dropped_by_clear_target_without_starting_or_spilling_into_next_turn(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("strict-steer-clear-target.jsonl");
        let t1_started = Arc::new(tokio::sync::Notify::new());
        let t1_release = Arc::new(tokio::sync::Notify::new());
        let (actor, cmd_tx, _rewind, probe, mut ev_rx) = build_actor_for_test(
            jsonl.clone(),
            dir.path().to_path_buf(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![
                sampler::ScriptedResponse::Gated {
                    started: Arc::clone(&t1_started),
                    release: Arc::clone(&t1_release),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("t1 done", vec![]),
                    }],
                },
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("t2 done", vec![]),
                }]),
            ],
        );
        let chat = actor.turn_ctx.chat.clone();
        let actor_task = tokio::spawn(actor.run());

        let emitted_queued_steer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let queued_flag = Arc::clone(&emitted_queued_steer);
        let drain_task = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if let SessionEvent::PromptQueued { prompt_id, .. } = &ev {
                    if prompt_id == "steer-drop" {
                        queued_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                ev_rx.finish_write();
            }
        });

        let (acc1_tx, acc1_rx) = oneshot::channel();
        let (res1_tx, res1_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SubmitSubagentUserPrompt {
                prompt_id: "t1".into(),
                text: "first turn".into(),
                image_spans: vec![],
                skill: None,
                expected_running_turn_id: None,
                steer_only: false,
                execution_permit: None,
                accept: acc1_tx,
                respond_to: res1_tx,
            })
            .unwrap();
        assert_eq!(acc1_rx.await.unwrap().as_deref(), Ok("t1"));
        tokio::time::timeout(std::time::Duration::from_secs(5), t1_started.notified())
            .await
            .expect("t1 did not start");

        // Enqueue a StrictSteer payload bound to running turn t1.
        let (acc_steer_tx, acc_steer_rx) = oneshot::channel();
        let (res_steer_tx, res_steer_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SubmitSubagentUserPrompt {
                prompt_id: "steer-drop".into(),
                text: "MUST_DROP_ON_EARLY_END".into(),
                image_spans: vec![],
                skill: None,
                expected_running_turn_id: Some("t1".into()),
                steer_only: true,
                execution_permit: None,
                accept: acc_steer_tx,
                respond_to: res_steer_tx,
            })
            .unwrap();
        assert_eq!(acc_steer_rx.await.unwrap().as_deref(), Ok("t1"));
        assert!(!emitted_queued_steer.load(std::sync::atomic::Ordering::SeqCst));

        // Cancel Turn 1 while gated so t1 never leases the steer and `complete_running_turn`
        // runs `clear_target(&run.key)` with `drop_queue: false`.
        let (cancel_tx, cancel_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::CancelTurn {
                expected_turn_id: Some("t1".into()),
                respond_to: cancel_tx,
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), cancel_rx)
                .await
                .expect("cancel_turn timeout")
                .unwrap(),
            tools::HostCancelOutcome::Confirmed
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), res1_rx)
                .await
                .expect("t1 cancel outcome timeout")
                .unwrap(),
            TurnOutcome::Cancelled
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), res_steer_rx)
                .await
                .expect("steer outcome timeout")
                .unwrap(),
            TurnOutcome::Cancelled,
            "clear_target must cancel uninjected StrictSteer payload"
        );

        // Give the actor loop a brief window to confirm no follow-up turn was automatically started.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            probe.submits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "dropped StrictSteer must not automatically start a new turn"
        );

        // Start a subsequent Turn 2 and confirm the dropped StrictSteer never spills into Turn 2.
        let (acc2_tx, acc2_rx) = oneshot::channel();
        let (res2_tx, res2_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SubmitSubagentUserPrompt {
                prompt_id: "t2".into(),
                text: "clean turn 2".into(),
                image_spans: vec![],
                skill: None,
                expected_running_turn_id: None,
                steer_only: false,
                execution_permit: None,
                accept: acc2_tx,
                respond_to: res2_tx,
            })
            .unwrap();
        assert_eq!(acc2_rx.await.unwrap().as_deref(), Ok("t2"));
        let t2_outcome = tokio::time::timeout(std::time::Duration::from_secs(5), res2_rx)
            .await
            .expect("t2 outcome timeout")
            .unwrap();
        assert!(matches!(t2_outcome, TurnOutcome::Completed { .. }));

        let items = chat.items().await.unwrap();
        assert!(
            !items.iter().any(|item| matches!(
                item,
                protocol::ConversationItem::User(u) if u.content.contains("MUST_DROP_ON_EARLY_END")
            )),
            "dropped StrictSteer must never spill into Turn 2 history: {items:?}"
        );
        let spilled_in_requests = probe.requests.lock().unwrap().iter().any(|req| {
            req.items.iter().any(|item| {
                matches!(
                    item,
                    protocol::ConversationItem::User(u) if u.content.contains("MUST_DROP_ON_EARLY_END")
                )
            })
        });
        assert!(
            !spilled_in_requests,
            "dropped StrictSteer must never spill into Turn 2 model requests"
        );

        let _ = cmd_tx.send(SessionCommand::Shutdown);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), actor_task).await;
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(5), chat.shutdown_history()).await;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), drain_task).await;
        assert!(
            !emitted_queued_steer.load(std::sync::atomic::Ordering::SeqCst),
            "StrictSteer must never emit PromptQueued"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupt_agent_preserves_background_wake_and_unrelated_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, _commands, _, _, _events) = build_actor_for_test(
            dir.path().join("mixed.jsonl"),
            dir.path().to_path_buf(),
            vec![],
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![],
        );
        let (wake_tx, mut wake_rx) = oneshot::channel();
        assert!(actor.enqueue_prompt(
            "background".into(),
            TurnRequest::BackgroundWake,
            wake_tx,
            None
        ));
        let (guidance_tx, mut guidance_rx) = oneshot::channel();
        assert!(actor.enqueue_prompt(
            "unrelated-guidance".into(),
            TurnRequest::Prompt {
                text: "approval correction".into(),
                image_spans: vec![],
                mention_source: MentionSource::Prompt,
            },
            guidance_tx,
            None,
        ));
        actor.queued.back_mut().unwrap().is_approval_guidance = true;
        let (agent_tx, agent_rx) = oneshot::channel();
        assert!(actor.enqueue_prompt(
            "claimed".into(),
            TurnRequest::AgentWake {
                turn_id: "claimed".into(),
                origin_message_id: Some("message".into()),
                execution_permit: None,
            },
            agent_tx,
            None
        ));
        let (tx, rx) = oneshot::channel();
        let pause = actor.turn_ctx.bridge.try_pause_commands().unwrap();
        actor.handle_agent_interrupt("claimed".into(), tx, pause);
        rx.await.unwrap();
        assert_eq!(agent_rx.await.unwrap(), TurnOutcome::Cancelled);
        assert_eq!(actor.queued.len(), 2);
        assert!(actor.has_pending_approval_guidance(Some("unrelated-guidance")));
        assert!(matches!(
            guidance_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            actor.queued[0].request,
            TurnRequest::BackgroundWake
        ));
        assert!(matches!(
            wake_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_guidance_obeys_controls_during_turn_settlement() {
        struct ScriptedGuidancePerm {
            inner: tools::AtomicPermission,
            reply: Mutex<Option<tools::ApprovalReply<tools::PermissionDecision>>>,
        }

        #[async_trait::async_trait]
        impl tools::PermissionHandle for ScriptedGuidancePerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::PermissionDecision {
                tools::PermissionDecision::Deny
            }

            async fn request_preview(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::PermissionDecision {
                tools::PermissionDecision::Deny
            }

            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::ApprovalReply<tools::PermissionDecision> {
                self.reply
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(tools::ApprovalReply::Decision(
                        tools::PermissionDecision::Deny,
                    ))
            }

            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn grant(&self, grant: tools::PermissionGrant) {
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &tools::PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        struct ChainProbeDrainer {
            calls: Mutex<Vec<(String, TurnOutcome, bool)>>,
        }

        #[async_trait::async_trait]
        impl super::super::AgentInboxDrainer for ChainProbeDrainer {
            async fn drain_ready(
                &self,
                _for_running_turn: bool,
                _close_if_empty: bool,
                _turn_id: &str,
            ) -> Result<usize, String> {
                Ok(0)
            }
            fn on_sampling_submitted(&self, _message_ids: &[String]) {}
            fn on_turn_finished_and_claim_next(
                &self,
                finished_turn_id: &str,
                outcome: &TurnOutcome,
                allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<super::super::NextAgentTurn> {
                self.calls.lock().unwrap().push((
                    finished_turn_id.to_string(),
                    outcome.clone(),
                    allow_chain,
                ));
                None
            }
        }

        fn write_tool_response(path: &std::path::Path) -> sampler::ScriptedResponse {
            let call = protocol::ToolCall {
                id: "call-denied".into(),
                name: "write_file".into(),
                arguments: serde_json::json!({
                    "file_path": path.to_string_lossy(),
                    "content": "blocked"
                })
                .to_string(),
            };
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("", vec![call]),
            }])
        }

        // Scenario 1: Normal PermissionDenied settlement dispatches guidance ahead of queued prompts & bg wakes,
        // preserves queue_edit_hold + original queue order, and passes allow_chain = false.
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let jsonl = cwd.join("guidance-priority.jsonl");
            let write_target = cwd.join("blocked.txt");

            let t1_started = Arc::new(tokio::sync::Notify::new());
            let t1_release = Arc::new(tokio::sync::Notify::new());
            let usage_hit = Arc::new(tokio::sync::Notify::new());
            let usage_resume = Arc::new(tokio::sync::Notify::new());
            let (mut actor, cmd_tx, _rewind, probe, mut ev_rx) = build_actor_for_test(
                jsonl,
                cwd.clone(),
                Vec::new(),
                "p1",
                SubagentOrigins::default(),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                vec![
                    sampler::ScriptedResponse::Gated {
                        started: Arc::clone(&t1_started),
                        release: Arc::clone(&t1_release),
                        events: vec![sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant(
                                "",
                                vec![protocol::ToolCall {
                                    id: "call-denied".into(),
                                    name: "write_file".into(),
                                    arguments: serde_json::json!({
                                        "file_path": write_target.to_string_lossy(),
                                        "content": "blocked"
                                    })
                                    .to_string(),
                                }],
                            ),
                        }],
                    },
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant(
                            "guided turn ok",
                            vec![],
                        ),
                    }]),
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("queued 1 ok", vec![]),
                    }]),
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("queued 2 ok", vec![]),
                    }]),
                ],
            );
            actor.turn_ctx.permission = Arc::new(ScriptedGuidancePerm {
                inner: tools::AtomicPermission::deny_by_default(),
                reply: Mutex::new(Some(tools::ApprovalReply::DenyWithGuidance(
                    "inspect existing files instead".into(),
                ))),
            });
            actor.turn_ctx.policy.writable_roots = vec![cwd.clone()];
            let drainer = Arc::new(ChainProbeDrainer {
                calls: Mutex::new(Vec::new()),
            });
            actor.turn_ctx.inbox_drainer = Some(drainer.clone());
            let pause_slot = Arc::clone(&actor.turn_ctx.test_hooks.inject_pause);
            *pause_slot.lock().unwrap() = Some(super::super::InjectTestPause {
                after_empty_lease: None,
                after_lease: None,
                after_persist: None,
                after_usage: Some(Arc::clone(&usage_hit)),
                after_config_commit: None,
                resume: Arc::clone(&usage_resume),
            });

            let chat = actor.turn_ctx.chat.clone();
            let denied_events = Arc::new(Mutex::new(Vec::new()));
            let denied_copy = Arc::clone(&denied_events);
            let drain_task = tokio::spawn(async move {
                while let Some(ev) = ev_rx.recv().await {
                    if let SessionEvent::TurnEnded {
                        prompt_id, outcome, ..
                    } = &ev
                    {
                        if matches!(outcome, TurnOutcome::PermissionDenied) {
                            denied_copy.lock().unwrap().push(prompt_id.clone());
                        }
                    }
                    ev_rx.finish_write();
                }
            });
            let actor_task = tokio::spawn(actor.run());

            let (res1_tx, res1_rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::Prompt {
                    prompt_id: "turn-old".into(),
                    text: "start write".into(),
                    image_spans: vec![],
                    route: FollowUpRoute::Queue,
                    respond_to: res1_tx,
                    accepted_to: None,
                    client_submission: None,
                })
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), t1_started.notified())
                .await
                .unwrap();

            // Queue two prompts and open an edit hold on q1 while turn-old is running.
            let (q1_tx, q1_rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::Prompt {
                    prompt_id: "q1".into(),
                    text: "queued one".into(),
                    image_spans: vec![],
                    route: FollowUpRoute::Queue,
                    respond_to: q1_tx,
                    accepted_to: None,
                    client_submission: None,
                })
                .unwrap();
            let (q2_tx, q2_rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::Prompt {
                    prompt_id: "q2".into(),
                    text: "queued two".into(),
                    image_spans: vec![],
                    route: FollowUpRoute::Queue,
                    respond_to: q2_tx,
                    accepted_to: None,
                    client_submission: None,
                })
                .unwrap();
            cmd_tx
                .send(SessionCommand::QueueBeginEdit {
                    prompt_id: "q1".into(),
                })
                .unwrap();

            t1_release.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(5), usage_hit.notified())
                .await
                .unwrap();

            // Release Usage pause: clear pause hook before resuming so subsequent turns settle freely.
            *pause_slot.lock().unwrap() = None;
            usage_resume.notify_one();
            assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);

            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if probe.submits.load(Ordering::SeqCst) >= 2 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            // Give actor brief time to prove q1 did not bypass queue_edit_hold.
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
            assert!(
                drainer
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, out, allow)| id == "turn-old"
                        && matches!(out, TurnOutcome::PermissionDenied)
                        && !*allow),
                "guidance dispatch must pass allow_chain = false"
            );

            // Abort edit so q1 and q2 run AFTER guidance in original order.
            cmd_tx
                .send(SessionCommand::QueueAbortEdit { drain: true })
                .unwrap();
            assert!(matches!(
                q1_rx.await.unwrap(),
                TurnOutcome::Completed { .. }
            ));
            assert!(matches!(
                q2_rx.await.unwrap(),
                TurnOutcome::Completed { .. }
            ));

            let user_texts: Vec<String> = chat
                .items()
                .await
                .unwrap()
                .into_iter()
                .filter_map(|item| {
                    let is_env = item.is_environment_context();
                    match item {
                        protocol::ConversationItem::User(u) if !is_env => Some(u.content.clone()),
                        _ => None,
                    }
                })
                .collect();
            assert_eq!(
                user_texts,
                vec![
                    "start write",
                    "inspect existing files instead",
                    "queued one",
                    "queued two",
                ]
            );
            let _ = cmd_tx.send(SessionCommand::Shutdown);
            let _ = actor_task.await;
            let _ = drain_task.await;
            assert_eq!(denied_events.lock().unwrap().as_slice(), ["turn-old"]);
            let _ = chat.shutdown_history().await;
        }

        // Scenario 2: Settlement controls during Usage pause (`Cancel`, `CancelTurn(old)`, `CancelTurn(other)`,
        // `ConfirmShutdown`, `ConfirmShutdownWithReport`, `Shutdown`, `Delete`, and non-PermissionDenied).
        enum ControlCase {
            CancelDropFalse,
            CancelDropTrue,
            CancelTurnOld,
            CancelTurnOther,
            ConfirmShutdown,
            ConfirmShutdownWithReport,
            Shutdown,
            Delete,
            CompletedNonDenied,
        }

        for case in [
            ControlCase::CancelDropFalse,
            ControlCase::CancelDropTrue,
            ControlCase::CancelTurnOld,
            ControlCase::CancelTurnOther,
            ControlCase::ConfirmShutdown,
            ControlCase::ConfirmShutdownWithReport,
            ControlCase::Shutdown,
            ControlCase::Delete,
            ControlCase::CompletedNonDenied,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let jsonl = cwd.join("settlement.jsonl");
            let write_target = cwd.join("blocked.txt");

            let t1_started = Arc::new(tokio::sync::Notify::new());
            let t1_release = Arc::new(tokio::sync::Notify::new());
            let usage_hit = Arc::new(tokio::sync::Notify::new());
            let usage_resume = Arc::new(tokio::sync::Notify::new());

            let first_resp = match case {
                ControlCase::CompletedNonDenied => sampler::ScriptedResponse::Gated {
                    started: Arc::clone(&t1_started),
                    release: Arc::clone(&t1_release),
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("completed", vec![]),
                    }],
                },
                _ => sampler::ScriptedResponse::Gated {
                    started: Arc::clone(&t1_started),
                    release: Arc::clone(&t1_release),
                    events: match write_tool_response(&write_target) {
                        sampler::ScriptedResponse::Events(ev) => ev,
                        _ => unreachable!(),
                    },
                },
            };

            let (mut actor, cmd_tx, _rewind, probe, mut ev_rx) = build_actor_for_test(
                jsonl,
                cwd.clone(),
                Vec::new(),
                "p1",
                SubagentOrigins::default(),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                vec![
                    first_resp,
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("turn-2", vec![]),
                    }]),
                ],
            );
            actor.turn_ctx.permission = Arc::new(ScriptedGuidancePerm {
                inner: tools::AtomicPermission::deny_by_default(),
                reply: Mutex::new(Some(tools::ApprovalReply::DenyWithGuidance(
                    "guided fix".into(),
                ))),
            });
            actor.turn_ctx.policy.writable_roots = vec![cwd.clone()];
            let pause_slot = Arc::clone(&actor.turn_ctx.test_hooks.inject_pause);
            *pause_slot.lock().unwrap() = Some(super::super::InjectTestPause {
                after_empty_lease: None,
                after_lease: None,
                after_persist: None,
                after_usage: Some(Arc::clone(&usage_hit)),
                after_config_commit: None,
                resume: Arc::clone(&usage_resume),
            });
            let guidance_slot = Arc::clone(&actor.turn_ctx.pending_approval_guidance);
            let old_owner = protocol::ExecutionOwner {
                session_id: actor.turn_ctx.executor_session_id.clone(),
                executor_id: Some(actor.turn_ctx.executor_session_id.clone()),
                turn_id: Some("turn-old".into()),
            };
            let chat = actor.turn_ctx.chat.clone();
            let denied_events = Arc::new(Mutex::new(Vec::new()));
            let denied_copy = Arc::clone(&denied_events);
            let drain_task = tokio::spawn(async move {
                while let Some(ev) = ev_rx.recv().await {
                    if let SessionEvent::TurnEnded {
                        prompt_id, outcome, ..
                    } = &ev
                    {
                        if matches!(outcome, TurnOutcome::PermissionDenied) {
                            denied_copy.lock().unwrap().push(prompt_id.clone());
                        }
                    }
                    ev_rx.finish_write();
                }
            });
            let mut actor_task = Some(tokio::spawn(actor.run()));

            let (res1_tx, res1_rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::Prompt {
                    prompt_id: "turn-old".into(),
                    text: "run turn-old".into(),
                    image_spans: vec![],
                    route: FollowUpRoute::Queue,
                    respond_to: res1_tx,
                    accepted_to: None,
                    client_submission: None,
                })
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), t1_started.notified())
                .await
                .unwrap();
            let mut q_keep_rx = if matches!(
                case,
                ControlCase::CancelDropFalse | ControlCase::CancelDropTrue
            ) {
                let (q_tx, q_rx) = oneshot::channel();
                cmd_tx
                    .send(SessionCommand::Prompt {
                        prompt_id: "q-keep".into(),
                        text: "must stay queued".into(),
                        image_spans: vec![],
                        route: FollowUpRoute::Queue,
                        respond_to: q_tx,
                        accepted_to: None,
                        client_submission: None,
                    })
                    .unwrap();
                Some(q_rx)
            } else {
                None
            };
            if matches!(case, ControlCase::CompletedNonDenied) {
                let _ = guidance_slot.record(&old_owner, "stale guidance".into());
            }
            t1_release.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(5), usage_hit.notified())
                .await
                .unwrap();

            // Send control while paused at Usage; also verify non-control order stays preserved.
            let (items_before_tx, items_before_rx) = oneshot::channel();
            let (thresh_after_tx, thresh_after_rx) = oneshot::channel();
            *pause_slot.lock().unwrap() = None;
            match case {
                ControlCase::CancelDropFalse | ControlCase::CancelDropTrue => {
                    let drop_q = matches!(case, ControlCase::CancelDropTrue);
                    let (cancel_tx, cancel_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::GetItems {
                            respond_to: items_before_tx,
                        })
                        .unwrap();
                    cmd_tx
                        .send(SessionCommand::Cancel {
                            drop_queue: drop_q,
                            quiet_drop: false,
                            respond_to: cancel_tx,
                        })
                        .unwrap();
                    cmd_tx
                        .send(SessionCommand::ReadAutoCompactThreshold {
                            respond_to: thresh_after_tx,
                        })
                        .unwrap();
                    usage_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert!(cancel_rx.await.is_ok());
                    assert!(items_before_rx.await.unwrap().is_ok());
                    assert!(thresh_after_rx.await.is_ok());
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                    let mut q_rx = q_keep_rx.take().expect("queued prompt receiver");
                    if drop_q {
                        assert_eq!(
                            tokio::time::timeout(std::time::Duration::from_secs(2), q_rx)
                                .await
                                .unwrap()
                                .unwrap(),
                            TurnOutcome::Cancelled
                        );
                    } else {
                        assert!(
                            matches!(q_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
                            "Cancel(drop_queue=false) must keep queued prompt pending without dropping or consuming it as guidance"
                        );
                        let items = chat.items().await.unwrap();
                        assert!(
                            !items.iter().any(|item| matches!(
                                item,
                                protocol::ConversationItem::User(u)
                                    if u.content == "must stay queued" || u.content == "guided fix"
                            )),
                            "neither queued prompt nor blocked guidance may run: {items:?}"
                        );
                    }
                    let _ = cmd_tx.send(SessionCommand::Shutdown);
                }
                ControlCase::CancelTurnOld => {
                    let (ct_tx, ct_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::CancelTurn {
                            expected_turn_id: Some("turn-old".into()),
                            respond_to: ct_tx,
                        })
                        .unwrap();
                    usage_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert_eq!(ct_rx.await.unwrap(), tools::HostCancelOutcome::StaleOrIdle);
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                    let _ = cmd_tx.send(SessionCommand::Shutdown);
                }
                ControlCase::CancelTurnOther => {
                    let (ct_tx, ct_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::CancelTurn {
                            expected_turn_id: Some("other-turn".into()),
                            respond_to: ct_tx,
                        })
                        .unwrap();
                    usage_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert_eq!(ct_rx.await.unwrap(), tools::HostCancelOutcome::StaleOrIdle);
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while probe.submits.load(Ordering::SeqCst) < 2 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    let _ = cmd_tx.send(SessionCommand::Shutdown);
                }
                ControlCase::ConfirmShutdown => {
                    let (sd_tx, sd_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::ConfirmShutdown { respond_to: sd_tx })
                        .unwrap();
                    usage_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert!(sd_rx.await.unwrap().is_ok());
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                }
                ControlCase::ConfirmShutdownWithReport => {
                    let (sd_tx, sd_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::ConfirmShutdownWithReport { respond_to: sd_tx })
                        .unwrap();
                    usage_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert!(sd_rx.await.unwrap().is_ok());
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                }
                ControlCase::Shutdown => {
                    cmd_tx.send(SessionCommand::Shutdown).unwrap();
                    usage_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        actor_task.take().expect("actor handle"),
                    )
                    .await
                    .expect("actor stopped on Shutdown")
                    .unwrap();
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                }
                ControlCase::Delete => {
                    let (del_tx, del_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::Delete { respond_to: del_tx })
                        .unwrap();
                    usage_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert!(del_rx.await.unwrap().is_ok());
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                }
                ControlCase::CompletedNonDenied => {
                    usage_resume.notify_one();
                    assert!(matches!(
                        res1_rx.await.unwrap(),
                        TurnOutcome::Completed { .. }
                    ));
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                    assert_eq!(guidance_slot.take(&old_owner), None);
                    let _ = cmd_tx.send(SessionCommand::Shutdown);
                }
            }
            if let Some(task) = actor_task.take() {
                let _ = task.await;
            }
            let _ = drain_task.await;
            if matches!(case, ControlCase::CompletedNonDenied) {
                assert!(denied_events.lock().unwrap().is_empty());
            } else {
                assert_eq!(denied_events.lock().unwrap().as_slice(), ["turn-old"]);
            }
            let _ = chat.shutdown_history().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_guidance_obeys_config_io_controls_during_config_commit() {
        struct ScriptedGuidancePerm {
            inner: tools::AtomicPermission,
            reply: Mutex<Option<tools::ApprovalReply<tools::PermissionDecision>>>,
        }

        #[async_trait::async_trait]
        impl tools::PermissionHandle for ScriptedGuidancePerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::PermissionDecision {
                tools::PermissionDecision::Deny
            }

            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::ApprovalReply<tools::PermissionDecision> {
                self.reply
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(tools::ApprovalReply::Decision(
                        tools::PermissionDecision::Deny,
                    ))
            }

            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn grant(&self, grant: tools::PermissionGrant) {
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &tools::PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        #[derive(Clone, Copy)]
        enum CommitControlCase {
            CancelDropFalse,
            CancelTurnOld,
        }

        for case in [
            CommitControlCase::CancelDropFalse,
            CommitControlCase::CancelTurnOld,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let jsonl = cwd.join("config-commit-controls.jsonl");
            let write_target = cwd.join("blocked.txt");

            let t1_started = Arc::new(tokio::sync::Notify::new());
            let t1_release = Arc::new(tokio::sync::Notify::new());
            let commit_hit = Arc::new(tokio::sync::Notify::new());
            let commit_resume = Arc::new(tokio::sync::Notify::new());

            let (mut actor, cmd_tx, _rewind, probe, mut ev_rx) = build_actor_for_test(
                jsonl,
                cwd.clone(),
                Vec::new(),
                "p1",
                SubagentOrigins::default(),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                vec![
                    sampler::ScriptedResponse::Gated {
                        started: Arc::clone(&t1_started),
                        release: Arc::clone(&t1_release),
                        events: vec![sampler::SamplingEvent::Completed {
                            request_id: String::new(),
                            response: protocol::ConversationResponse::assistant(
                                "",
                                vec![protocol::ToolCall {
                                    id: "call-write".into(),
                                    name: "write_file".into(),
                                    arguments: serde_json::json!({
                                        "file_path": write_target.to_string_lossy(),
                                        "content": "blocked"
                                    })
                                    .to_string(),
                                }],
                            ),
                        }],
                    },
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("unexpected", vec![]),
                    }]),
                ],
            );
            actor.turn_ctx.permission = Arc::new(ScriptedGuidancePerm {
                inner: tools::AtomicPermission::deny_by_default(),
                reply: Mutex::new(Some(tools::ApprovalReply::DenyWithGuidance(
                    "guided fix".into(),
                ))),
            });
            actor.turn_ctx.policy.writable_roots = vec![cwd.clone()];
            let pause_slot = Arc::clone(&actor.turn_ctx.test_hooks.inject_pause);
            *pause_slot.lock().unwrap() = Some(super::super::InjectTestPause {
                after_empty_lease: None,
                after_lease: None,
                after_persist: None,
                after_usage: None,
                after_config_commit: Some(Arc::clone(&commit_hit)),
                resume: Arc::clone(&commit_resume),
            });
            let chat = actor.turn_ctx.chat.clone();
            let drain_task = tokio::spawn(async move {
                while ev_rx.recv().await.is_some() {
                    ev_rx.finish_write();
                }
            });
            let actor_task = tokio::spawn(actor.run());

            let (res1_tx, res1_rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::Prompt {
                    prompt_id: "turn-old".into(),
                    text: "run turn-old".into(),
                    image_spans: vec![],
                    route: FollowUpRoute::Queue,
                    respond_to: res1_tx,
                    accepted_to: None,
                    client_submission: None,
                })
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), t1_started.notified())
                .await
                .unwrap();

            let (q_tx, mut q_rx) = oneshot::channel();
            if matches!(case, CommitControlCase::CancelDropFalse) {
                cmd_tx
                    .send(SessionCommand::Prompt {
                        prompt_id: "q-commit".into(),
                        text: "queued during config commit".into(),
                        image_spans: vec![],
                        route: FollowUpRoute::Queue,
                        respond_to: q_tx,
                        accepted_to: None,
                        client_submission: None,
                    })
                    .unwrap();
            } else {
                drop(q_tx);
            }

            t1_release.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(5), commit_hit.notified())
                .await
                .unwrap();
            *pause_slot.lock().unwrap() = None;

            match case {
                CommitControlCase::CancelDropFalse => {
                    let (cancel_tx, cancel_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::Cancel {
                            drop_queue: false,
                            quiet_drop: false,
                            respond_to: cancel_tx,
                        })
                        .unwrap();
                    let (read_tx, read_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::ReadConfig {
                            respond_to: read_tx,
                        })
                        .unwrap();
                    assert!(read_rx.await.is_ok());
                    commit_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert!(cancel_rx.await.is_ok());
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                    assert!(matches!(
                        q_rx.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ));
                }
                CommitControlCase::CancelTurnOld => {
                    let (ct_tx, ct_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::CancelTurn {
                            expected_turn_id: Some("turn-old".into()),
                            respond_to: ct_tx,
                        })
                        .unwrap();
                    let (read_tx, read_rx) = oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::ReadConfig {
                            respond_to: read_tx,
                        })
                        .unwrap();
                    assert!(read_rx.await.is_ok());
                    commit_resume.notify_one();
                    assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);
                    assert_eq!(ct_rx.await.unwrap(), tools::HostCancelOutcome::StaleOrIdle);
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
                }
            }

            let _ = cmd_tx.send(SessionCommand::Shutdown);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), actor_task).await;
            let _ = drain_task.await;
            let _ = chat.shutdown_history().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ask_user_resume_restores_approval_guidance_owner_for_tool_approvals() {
        use std::collections::VecDeque;

        struct ScriptedAskResumePerm {
            inner: tools::AtomicPermission,
            preview_replies: Mutex<VecDeque<tools::ApprovalReply<tools::PermissionDecision>>>,
            once_replies: Mutex<VecDeque<tools::ApprovalReply<tools::OnceApprovalReply>>>,
            asks: std::sync::atomic::AtomicUsize,
            once_asks: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl tools::PermissionHandle for ScriptedAskResumePerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::PermissionDecision {
                tools::PermissionDecision::Deny
            }

            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::ApprovalReply<tools::PermissionDecision> {
                self.asks.fetch_add(1, Ordering::SeqCst);
                self.preview_replies.lock().unwrap().pop_front().unwrap_or(
                    tools::ApprovalReply::Decision(tools::PermissionDecision::Deny),
                )
            }

            async fn request_once_reply(
                &self,
                _request: &tools::OnceApprovalRequest,
            ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
                self.once_asks.fetch_add(1, Ordering::SeqCst);
                self.once_replies.lock().unwrap().pop_front().unwrap_or(
                    tools::ApprovalReply::Decision(tools::OnceApprovalReply::Denied),
                )
            }

            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn grant(&self, grant: tools::PermissionGrant) {
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &tools::PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        struct ToggleTrustSource {
            trust: Mutex<crate::host::WorkspaceTrust>,
        }

        #[async_trait::async_trait]
        impl crate::host::WorkspaceTrustSource for ToggleTrustSource {
            async fn resolve(
                &self,
                _ws: &protocol::WorkspaceIdentity,
            ) -> crate::host::WorkspaceTrust {
                *self.trust.lock().unwrap()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let jsonl = cwd.join("ask-resume-approval.jsonl");
        let target_a = cwd.join("a.txt");
        let target_b = cwd.join("b.txt");
        let target_c = cwd.join("c.txt");
        let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
        let trust_src = Arc::new(ToggleTrustSource {
            trust: Mutex::new(crate::host::WorkspaceTrust::Trusted),
        });

        let write_call = |id: &str, path: &std::path::Path, content: &str| protocol::ToolCall {
            id: id.into(),
            name: "write_file".into(),
            arguments: serde_json::json!({
                "file_path": path.to_string_lossy(),
                "content": content
            })
            .to_string(),
        };
        let ask_call = |id: &str, q: &str| protocol::ToolCall {
            id: id.into(),
            name: "ask_user".into(),
            arguments: serde_json::json!({
                "questions": [{
                    "header": "Question",
                    "question": q,
                    "options": [
                        {"label": "Yes", "description": "Proceed"},
                        {"label": "No", "description": "Stop"}
                    ]
                }]
            })
            .to_string(),
        };

        let (mut actor, cmd_tx, _rewind, _probe, mut ev_rx) = build_actor_for_test(
            jsonl,
            cwd.clone(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            vec![
                // Turn 1: ask_user -> sets actor_managed = true and clears active_owner on WaitingUser.
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![ask_call("ask-1", "first?")],
                    ),
                }]),
                // Turn 2 (resumed via start_waiting_answer_with_opts): writes a.txt (Allow) and
                // b.txt (AllowSession) and then re-writes b.txt (granted without re-prompting!),
                // then triggers ask_user #2.
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![write_call("w-allow", &target_a, "from-y")],
                    ),
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![write_call("w-sess-1", &target_b, "from-a-1")],
                    ),
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![write_call("w-sess-2", &target_b, "from-a-2")],
                    ),
                }]),
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![ask_call("ask-2", "untrusted?")],
                    ),
                }]),
                // Turn 4 (resumed while Untrusted): triggers Once request -> c guidance!
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![write_call("w-once-c", &target_c, "blocked")],
                    ),
                }]),
                // Turn 5 (dispatched from c guidance inside resumed WaitingUser turn): finishes cleanly.
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "resumed-guided-ok",
                        vec![],
                    ),
                }]),
            ],
        );

        let perm = Arc::new(ScriptedAskResumePerm {
            inner: tools::AtomicPermission::deny_by_default(),
            preview_replies: Mutex::new(VecDeque::from([
                tools::ApprovalReply::Decision(tools::PermissionDecision::Allow),
                tools::ApprovalReply::Decision(tools::PermissionDecision::AllowSession),
            ])),
            once_replies: Mutex::new(VecDeque::from([tools::ApprovalReply::DenyWithGuidance(
                "skip writing in untrusted workspace".into(),
            )])),
            asks: std::sync::atomic::AtomicUsize::new(0),
            once_asks: std::sync::atomic::AtomicUsize::new(0),
        });
        actor.turn_ctx.permission = Arc::clone(&perm) as Arc<dyn tools::PermissionHandle>;
        actor.turn_ctx.policy.writable_roots = vec![cwd.clone()];
        actor.turn_ctx.workspace = Some(ws);
        actor.turn_ctx.workspace_trust_source = Some(Arc::clone(&trust_src) as _);

        let chat = actor.turn_ctx.chat.clone();
        let drain_task = tokio::spawn(async move {
            while ev_rx.recv().await.is_some() {
                ev_rx.finish_write();
            }
        });
        let actor_task = tokio::spawn(actor.run());

        let (t1_tx, t1_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "t-ask-1".into(),
                text: "start ask".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: t1_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        assert!(matches!(
            t1_rx.await.unwrap(),
            TurnOutcome::WaitingUser { .. }
        ));

        let (t2_tx, t2_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "t-resume-trusted".into(),
                text: "answer 1".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: t2_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        assert!(matches!(
            t2_rx.await.unwrap(),
            TurnOutcome::WaitingUser { .. }
        ));
        assert_eq!(perm.asks.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read_to_string(&target_a).unwrap(), "from-y");
        assert_eq!(std::fs::read_to_string(&target_b).unwrap(), "from-a-2");

        *trust_src.trust.lock().unwrap() = crate::host::WorkspaceTrust::Untrusted;
        let (t3_tx, t3_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "t-resume-untrusted".into(),
                text: "answer 2".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: t3_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        assert_eq!(
            t3_rx.await.unwrap(),
            TurnOutcome::PermissionDenied,
            "resumed ask_user turn must accept Once c guidance instead of converting it to Cancelled"
        );
        assert_eq!(perm.once_asks.load(Ordering::SeqCst), 1);

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let items = chat.items().await.unwrap();
                if items.iter().any(|item| {
                    matches!(
                        item,
                        protocol::ConversationItem::Assistant(a) if a.content == "resumed-guided-ok"
                    )
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("guidance turn dispatched from resumed ask_user turn must complete");

        let _ = cmd_tx.send(SessionCommand::Shutdown);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), actor_task).await;
        let _ = drain_task.await;
        let _ = chat.shutdown_history().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_approval_guidance_reliable_start_failure_re_inserts_release_token() {
        struct ReliableGuidancePerm;

        #[async_trait::async_trait]
        impl tools::PermissionHandle for ReliableGuidancePerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::PermissionDecision {
                tools::PermissionDecision::Deny
            }

            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::ApprovalReply<tools::PermissionDecision> {
                tools::ApprovalReply::DenyWithGuidance("retry via prompt".into())
            }

            fn set_bypass(&self, _on: bool) {}
            fn bypass(&self) -> bool {
                false
            }
            fn set_accept_edits(&self, _on: bool) {}
            fn accept_edits(&self) -> bool {
                false
            }
            fn grant(&self, _grant: tools::PermissionGrant) {}
            fn is_granted(&self, _grant: &tools::PermissionGrant) -> bool {
                false
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let write_target = cwd.join("blocked.txt");
        let budget = protocol::ContentBudget::new(64 * 1024, 8 * 1024 * 1024);
        let chat = chat::ChatStateHandle::spawn_with_environment_budget(
            cwd.join("reliable-guidance.jsonl"),
            "sys".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();

        let t1_started = Arc::new(tokio::sync::Notify::new());
        let t1_release = Arc::new(tokio::sync::Notify::new());
        let usage_hit = Arc::new(tokio::sync::Notify::new());
        let usage_resume = Arc::new(tokio::sync::Notify::new());

        let (sampler, probe) = sampler::scripted_handle(vec![
            sampler::ScriptedResponse::Gated {
                started: Arc::clone(&t1_started),
                release: Arc::clone(&t1_release),
                events: vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant(
                        "",
                        vec![protocol::ToolCall {
                            id: "call-write".into(),
                            name: "write_file".into(),
                            arguments: serde_json::json!({
                                "file_path": write_target.to_string_lossy(),
                                "content": "x"
                            })
                            .to_string(),
                        }],
                    ),
                }],
            },
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("recovered-ok", vec![]),
            }]),
        ]);

        let scope =
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "p1", "gpt-5");
        let policy = tools::SessionPolicy {
            writable_roots: vec![cwd.clone()],
            ..Default::default()
        };
        let handle = crate::AgentHost::new_session_with_handles(
            cwd,
            sampler,
            chat.clone(),
            Arc::new(ReliableGuidancePerm),
            crate::SessionWiring::new(scope)
                .with_policy(policy)
                .with_delivery_policy(crate::EventDeliveryPolicy::Reliable(budget)),
        );
        let mut events = handle.subscribe().unwrap();
        let drain_task = tokio::spawn(async move {
            while events.recv().await.is_some() {
                events.finish_write();
            }
        });

        handle.set_inject_test_pause(Some(super::super::InjectTestPause {
            after_empty_lease: None,
            after_lease: None,
            after_persist: None,
            after_usage: Some(Arc::clone(&usage_hit)),
            after_config_commit: None,
            resume: Arc::clone(&usage_resume),
        }));

        let (res1_tx, res1_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "turn-old".into(),
            text: "trigger guidance".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to: res1_tx,
            accepted_to: None,
            client_submission: None,
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), t1_started.notified())
            .await
            .unwrap();
        t1_release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), usage_hit.notified())
            .await
            .unwrap();

        // Deliver ReleaseTurn BEFORE dispatch_approval_guidance runs, then force guidance
        // start_turn to fail admission so `!started` falls back to `finish_worker`.
        handle.send(SessionCommand::ReleaseTurn {
            prompt_id: "turn-old".into(),
        });
        let block_next = Arc::new(AtomicBool::new(true));
        let block_flag = Arc::clone(&block_next);
        *handle.hub().turn_admission.lock().unwrap() = Some(Arc::new(move |_| {
            if block_flag.swap(false, Ordering::SeqCst) {
                Err("admission failed for guidance".into())
            } else {
                Ok(())
            }
        }));

        handle.set_inject_test_pause(None);
        usage_resume.notify_one();
        assert_eq!(res1_rx.await.unwrap(), TurnOutcome::PermissionDenied);

        // If `released_turns` was NOT re-inserted before `finish_worker`, `holding_release`
        // would stay stuck forever and the follow-up turn would never start.
        let (res2_tx, res2_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "turn-after".into(),
            text: "recovered prompt".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to: res2_tx,
            accepted_to: None,
            client_submission: None,
        });
        let out2 = tokio::time::timeout(std::time::Duration::from_secs(5), res2_rx)
            .await
            .expect("follow-up prompt must not wedge in holding_release")
            .unwrap();
        assert!(matches!(out2, TurnOutcome::Completed { .. }), "{out2:?}");
        assert_eq!(probe.submits.load(Ordering::SeqCst), 2);

        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        let _ = drain_task.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_guidance_handoff_precedes_turn_ended_event_and_post_settled_hook() {
        struct EventOrderSpyDrainer {
            ev_rx: Mutex<super::super::SessionEventReceiver>,
            log: Arc<Mutex<Vec<String>>>,
            handoff_turn_id: Option<String>,
        }

        impl EventOrderSpyDrainer {
            fn drain_events_into_log(&self, label: &str) {
                let mut rx = self.ev_rx.lock().unwrap();
                while let Ok(ev) = rx.try_recv() {
                    rx.finish_write();
                    if let SessionEvent::TurnEnded {
                        prompt_id, outcome, ..
                    } = ev
                    {
                        self.log
                            .lock()
                            .unwrap()
                            .push(format!("{label}:TurnEnded({prompt_id}:{outcome:?})"));
                    }
                }
            }
        }

        #[async_trait::async_trait]
        impl super::super::AgentInboxDrainer for EventOrderSpyDrainer {
            async fn drain_ready(
                &self,
                _for_running_turn: bool,
                _close_if_empty: bool,
                _turn_id: &str,
            ) -> Result<usize, String> {
                Ok(0)
            }
            fn on_sampling_submitted(&self, _message_ids: &[String]) {}
            fn on_turn_finished_and_claim_next(
                &self,
                finished_turn_id: &str,
                outcome: &TurnOutcome,
                allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<super::super::NextAgentTurn> {
                self.drain_events_into_log("before_finished_claim");
                self.log.lock().unwrap().push(format!(
                    "on_turn_finished_and_claim_next({finished_turn_id}:{outcome:?}:allow_chain={allow_chain})"
                ));
                None
            }
            fn on_turn_denied_with_guidance(&self, finished_turn_id: &str) -> GuidanceHandoff {
                self.drain_events_into_log("before_handoff");
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("on_turn_denied_with_guidance({finished_turn_id})"));
                match &self.handoff_turn_id {
                    Some(next_id) => GuidanceHandoff::Handoff(super::super::NextAgentTurn {
                        turn_id: next_id.clone(),
                        origin_message_id: None,
                        execution_permit: None,
                    }),
                    None => GuidanceHandoff::NotNeeded,
                }
            }
        }

        struct ScriptedReplyPerm {
            inner: tools::AtomicPermission,
            reply: Mutex<Option<tools::ApprovalReply<tools::PermissionDecision>>>,
        }

        #[async_trait::async_trait]
        impl tools::PermissionHandle for ScriptedReplyPerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::PermissionDecision {
                tools::PermissionDecision::Deny
            }
            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::ApprovalReply<tools::PermissionDecision> {
                self.reply
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(tools::ApprovalReply::Decision(
                        tools::PermissionDecision::Deny,
                    ))
            }
            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn grant(&self, grant: tools::PermissionGrant) {
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &tools::PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let write_target = cwd.join("race-order.txt");
        let scripts = vec![
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "call-1".into(),
                        name: "write_file".into(),
                        arguments: serde_json::json!({
                            "file_path": write_target.to_string_lossy(),
                            "content": "v1"
                        })
                        .to_string(),
                    }],
                ),
            }]),
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("guided-ok", vec![]),
            }]),
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "call-2".into(),
                        name: "write_file".into(),
                        arguments: serde_json::json!({
                            "file_path": write_target.to_string_lossy(),
                            "content": "v2"
                        })
                        .to_string(),
                    }],
                ),
            }]),
        ];
        let (mut actor, cmd_tx, _rewind, _probe, ev_rx) = build_actor_for_test(
            cwd.join("race-order.jsonl"),
            cwd.clone(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            scripts,
        );
        actor.turn_ctx.policy = tools::SessionPolicy {
            writable_roots: vec![cwd.clone()],
            ..Default::default()
        };
        actor.turn_ctx.permission = Arc::new(ScriptedReplyPerm {
            inner: tools::AtomicPermission::deny_by_default(),
            reply: Mutex::new(Some(tools::ApprovalReply::DenyWithGuidance(
                "try a different path".into(),
            ))),
        });
        let log = Arc::new(Mutex::new(Vec::new()));
        let drainer = Arc::new(EventOrderSpyDrainer {
            ev_rx: Mutex::new(ev_rx),
            log: Arc::clone(&log),
            handoff_turn_id: Some("turn-guided-next".into()),
        });
        actor.turn_ctx.inbox_drainer =
            Some(Arc::clone(&drainer) as Arc<dyn super::super::AgentInboxDrainer>);
        let actor_task = tokio::spawn(actor.run());

        // Turn 1: PermissionDenied + `c` guidance must hand off BEFORE `TurnEnded` is sent.
        let (r1_tx, r1_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "turn-denied-1".into(),
                text: "run turn 1".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: r1_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), r1_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::PermissionDenied
        );
        // Wait briefly for Turn 2 (`turn-guided-next`) to settle and emit its completion claim.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                drainer.drain_events_into_log("settled");
                if log.lock().unwrap().iter().any(|entry| {
                    entry.contains("on_turn_finished_and_claim_next(turn-guided-next:")
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("guided handoff turn must finish");

        // Turn 3: Plain Deny (no guidance) must still emit TurnEnded BEFORE on_turn_finished_and_claim_next.
        let (r3_tx, r3_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "turn-plain-deny".into(),
                text: "run turn 3".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: r3_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), r3_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::PermissionDenied
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|entry| entry.contains("on_turn_finished_and_claim_next(turn-plain-deny:"))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("plain deny claim must run");

        let events_log = log.lock().unwrap().clone();
        let handoff_idx = events_log
            .iter()
            .position(|e| e == "on_turn_denied_with_guidance(turn-denied-1)")
            .expect("handoff callback must run");
        let t1_ended_idx = events_log
            .iter()
            .position(|e| e.contains("TurnEnded(turn-denied-1:PermissionDenied)"))
            .expect("turn-denied-1 TurnEnded must be emitted");
        assert!(
            handoff_idx < t1_ended_idx,
            "on_turn_denied_with_guidance MUST run strictly BEFORE TurnEnded(turn-denied-1) is sent: {events_log:?}"
        );
        assert!(
            !events_log
                .iter()
                .any(|e| e.starts_with("on_turn_finished_and_claim_next(turn-denied-1:")),
            "handed-off denied turn must skip on_turn_finished_and_claim_next: {events_log:?}"
        );
        assert!(
            events_log
                .iter()
                .any(|e| e == "before_finished_claim:TurnEnded(turn-plain-deny:PermissionDenied)"),
            "non-guidance TurnEnded must precede on_turn_finished_and_claim_next: {events_log:?}"
        );

        let _ = cmd_tx.send(SessionCommand::Shutdown);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), actor_task).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_guidance_holding_release_cancel_and_cancel_turn_preserve_user_queue() {
        struct PermitDropFlag(Arc<AtomicBool>);
        impl Drop for PermitDropFlag {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }

        struct ScriptedReliablePerm {
            inner: tools::AtomicPermission,
            replies: Mutex<VecDeque<tools::ApprovalReply<tools::PermissionDecision>>>,
        }

        #[async_trait::async_trait]
        impl tools::PermissionHandle for ScriptedReliablePerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::PermissionDecision {
                tools::PermissionDecision::Deny
            }
            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<tools::PermissionGrant>,
            ) -> tools::ApprovalReply<tools::PermissionDecision> {
                self.replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(tools::ApprovalReply::Decision(
                        tools::PermissionDecision::Deny,
                    ))
            }
            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn grant(&self, grant: tools::PermissionGrant) {
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &tools::PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        struct HandoffDrainer {
            next_ids: Mutex<VecDeque<String>>,
            permit_alive: Arc<AtomicBool>,
            finished: Mutex<Vec<(String, TurnOutcome, bool)>>,
            settled_notify: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl super::super::AgentInboxDrainer for HandoffDrainer {
            async fn drain_ready(
                &self,
                _for_running_turn: bool,
                _close_if_empty: bool,
                _turn_id: &str,
            ) -> Result<usize, String> {
                Ok(0)
            }
            fn on_sampling_submitted(&self, _message_ids: &[String]) {}
            fn on_turn_finished_and_claim_next(
                &self,
                finished_turn_id: &str,
                outcome: &TurnOutcome,
                allow_chain: bool,
                _drop_followups: bool,
            ) -> Option<super::super::NextAgentTurn> {
                self.finished.lock().unwrap().push((
                    finished_turn_id.to_string(),
                    outcome.clone(),
                    allow_chain,
                ));
                self.settled_notify.notify_waiters();
                None
            }
            fn on_turn_denied_with_guidance(&self, _finished_turn_id: &str) -> GuidanceHandoff {
                let turn_id = self.next_ids.lock().unwrap().pop_front().unwrap();
                self.permit_alive.store(true, Ordering::SeqCst);
                GuidanceHandoff::Handoff(super::super::NextAgentTurn {
                    turn_id,
                    origin_message_id: None,
                    execution_permit: Some(Arc::new(PermitDropFlag(Arc::clone(
                        &self.permit_alive,
                    )))),
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let write_target = cwd.join("held-release.txt");
        let t1_started = Arc::new(tokio::sync::Notify::new());
        let t1_release = Arc::new(tokio::sync::Notify::new());
        let t2_started = Arc::new(tokio::sync::Notify::new());
        let t2_release = Arc::new(tokio::sync::Notify::new());
        let deny_call_gated =
            |id: &str, started: Arc<tokio::sync::Notify>, release: Arc<tokio::sync::Notify>| {
                sampler::ScriptedResponse::Gated {
                    started,
                    release,
                    events: vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant(
                            "",
                            vec![protocol::ToolCall {
                                id: id.into(),
                                name: "write_file".into(),
                                arguments: serde_json::json!({
                                    "file_path": write_target.to_string_lossy(),
                                    "content": "blocked"
                                })
                                .to_string(),
                            }],
                        ),
                    }],
                }
            };
        let scripts = vec![
            deny_call_gated("call-1", Arc::clone(&t1_started), Arc::clone(&t1_release)),
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("user-q1-done", vec![]),
            }]),
            deny_call_gated("call-2", Arc::clone(&t2_started), Arc::clone(&t2_release)),
            sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("user-q2-done", vec![]),
            }]),
        ];
        let budget = protocol::ContentBudget::new(64 * 1024, 8 * 1024 * 1024);
        let jsonl = cwd.join("holding-cancel.jsonl");
        let (mut actor, cmd_tx, _rewind, probe, mut ev_rx) = build_actor_for_test(
            jsonl.clone(),
            cwd.clone(),
            Vec::new(),
            "p1",
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            scripts,
        );
        let old_chat = actor.turn_ctx.chat.clone();
        old_chat.shutdown_history().await.unwrap();
        actor.turn_ctx.chat = chat::ChatStateHandle::spawn_with_environment_budget(
            jsonl,
            "sys".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        actor.turn_ctx.policy = tools::SessionPolicy {
            writable_roots: vec![cwd.clone()],
            ..Default::default()
        };
        actor
            .turn_ctx
            .sampler
            .set_content_budget(Some(Arc::clone(&budget)));
        actor.turn_ctx.events.bind_identity(
            "holding-cancel",
            "holding-cancel",
            &actor.turn_ctx.chat.path(),
            0,
        );
        actor.turn_ctx.executor_session_id = "holding-cancel".into();
        actor.turn_ctx.events = actor
            .turn_ctx
            .events
            .clone()
            .with_policy(crate::EventDeliveryPolicy::Reliable(budget));
        actor.turn_ctx.resume_queue_after_cancel = true;
        actor.turn_ctx.permission = Arc::new(ScriptedReliablePerm {
            inner: tools::AtomicPermission::deny_by_default(),
            replies: Mutex::new(VecDeque::from([
                tools::ApprovalReply::DenyWithGuidance("cancelled guidance 1".into()),
                tools::ApprovalReply::DenyWithGuidance("cancelled guidance 2".into()),
            ])),
        });
        let permit_alive = Arc::new(AtomicBool::new(false));
        let settled_notify = Arc::new(tokio::sync::Notify::new());
        let drainer = Arc::new(HandoffDrainer {
            next_ids: Mutex::new(VecDeque::from([
                "guidance-1".to_string(),
                "guidance-2".to_string(),
            ])),
            permit_alive: Arc::clone(&permit_alive),
            finished: Mutex::new(Vec::new()),
            settled_notify: Arc::clone(&settled_notify),
        });
        actor.turn_ctx.inbox_drainer =
            Some(Arc::clone(&drainer) as Arc<dyn super::super::AgentInboxDrainer>);
        let actor_task = tokio::spawn(actor.run());

        // Part A: `Cancel { drop_queue: false }` while parked in `holding_release`.
        let (r1_tx, r1_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "turn-1".into(),
                text: "first denied turn".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: r1_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), t1_started.notified())
            .await
            .unwrap();
        let (q1_tx, q1_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "user-q1".into(),
                text: "preserve user q1".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: q1_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        t1_release.notify_one();

        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), r1_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::PermissionDenied
        );

        let mut latest_queue = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut saw_ended = false;
            let mut saw_queued = false;
            while !(saw_ended && saw_queued) {
                let ev = ev_rx.recv().await.unwrap();
                match &ev {
                    SessionEvent::TurnEnded { prompt_id, .. } if prompt_id == "turn-1" => {
                        saw_ended = true;
                    }
                    SessionEvent::PromptQueued { prompt_id, .. } if prompt_id == "guidance-1" => {
                        saw_queued = true;
                    }
                    SessionEvent::PromptQueueState { queued, .. } => {
                        latest_queue = queued.iter().map(|q| q.prompt_id.clone()).collect();
                    }
                    _ => {}
                }
                ev_rx.finish_write();
            }
        })
        .await
        .expect("must enter holding_release with guidance-1 queued");
        assert!(permit_alive.load(Ordering::SeqCst));
        assert_eq!(probe.submits.load(Ordering::SeqCst), 1);

        let (c1_tx, c1_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Cancel {
                drop_queue: false,
                quiet_drop: false,
                respond_to: c1_tx,
            })
            .unwrap();
        let restored1 = tokio::time::timeout(std::time::Duration::from_secs(5), c1_rx)
            .await
            .expect("Cancel during holding_release must ack promptly")
            .unwrap();
        assert!(restored1.is_empty());
        assert!(
            !permit_alive.load(Ordering::SeqCst),
            "Cancel during holding_release must drop synthetic guidance execution permit"
        );
        assert!(
            drainer
                .finished
                .lock()
                .unwrap()
                .iter()
                .any(|(id, out, allow)| id == "guidance-1"
                    && *out == TurnOutcome::Cancelled
                    && !*allow),
            "Cancel during holding_release must notify drainer for guidance-1: {:?}",
            drainer.finished.lock().unwrap()
        );

        // Drain PromptCompletedBeforeStart & PromptQueueState before releasing `turn-1`.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut saw_before_start = false;
            while !saw_before_start {
                let ev = ev_rx.recv().await.unwrap();
                match &ev {
                    SessionEvent::PromptCompletedBeforeStart {
                        prompt_id,
                        outcome: TurnOutcome::Cancelled,
                        ..
                    } if prompt_id == "guidance-1" => {
                        saw_before_start = true;
                    }
                    SessionEvent::PromptQueueState { queued, .. } => {
                        latest_queue = queued.iter().map(|q| q.prompt_id.clone()).collect();
                    }
                    _ => {}
                }
                ev_rx.finish_write();
            }
        })
        .await
        .expect("guidance-1 must emit PromptCompletedBeforeStart(Cancelled)");
        assert_eq!(latest_queue, vec!["user-q1".to_string()]);

        cmd_tx
            .send(SessionCommand::ReleaseTurn {
                prompt_id: "turn-1".into(),
            })
            .unwrap();
        // Wait for user-q1 to finish without auto-releasing turn-2 yet.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut q1_ended = false;
            while !q1_ended {
                let ev = ev_rx.recv().await.unwrap();
                if let SessionEvent::TurnEnded { prompt_id, .. } = &ev {
                    if prompt_id == "user-q1" {
                        q1_ended = true;
                    }
                }
                if let Some(tok) = ev_rx.last_write_token() {
                    ev_rx.finish_write_token(tok);
                } else {
                    ev_rx.finish_write();
                }
            }
        })
        .await
        .expect("user-q1 TurnEnded");

        let out_q1 = tokio::time::timeout(std::time::Duration::from_secs(5), q1_rx)
            .await
            .expect("user-q1 must run after ReleaseTurn when resume_queue_after_cancel=true")
            .unwrap();
        assert_eq!(
            out_q1,
            TurnOutcome::Completed {
                final_text: "user-q1-done".into()
            }
        );
        cmd_tx
            .send(SessionCommand::ReleaseTurn {
                prompt_id: "user-q1".into(),
            })
            .unwrap();

        // Part B: `CancelTurn { expected_turn_id: Some("guidance-2") }` while parked in `holding_release`.
        let (r2_tx, r2_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "turn-2".into(),
                text: "second denied turn".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: r2_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), t2_started.notified())
            .await
            .unwrap();
        let (q2_tx, q2_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                prompt_id: "user-q2".into(),
                text: "preserve user q2".into(),
                image_spans: vec![],
                route: FollowUpRoute::Queue,
                respond_to: q2_tx,
                accepted_to: None,
                client_submission: None,
            })
            .unwrap();
        t2_release.notify_one();

        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), r2_rx)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::PermissionDenied
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut saw_ended = false;
            let mut saw_queued = false;
            while !(saw_ended && saw_queued) {
                let ev = ev_rx.recv().await.unwrap();
                match &ev {
                    SessionEvent::TurnEnded { prompt_id, .. } if prompt_id == "turn-2" => {
                        saw_ended = true;
                    }
                    SessionEvent::PromptQueued { prompt_id, .. } if prompt_id == "guidance-2" => {
                        saw_queued = true;
                    }
                    SessionEvent::PromptQueueState { queued, .. } => {
                        latest_queue = queued.iter().map(|q| q.prompt_id.clone()).collect();
                    }
                    _ => {}
                }
                if let Some(tok) = ev_rx.last_write_token() {
                    ev_rx.finish_write_token(tok);
                } else {
                    ev_rx.finish_write();
                }
            }
        })
        .await
        .expect("must enter holding_release with guidance-2 queued");
        assert!(permit_alive.load(Ordering::SeqCst));

        // Stale CancelTurn IDs while idle in holding_release must still return StaleOrIdle.
        let (stale_tx, stale_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::CancelTurn {
                expected_turn_id: Some("turn-2".into()),
                respond_to: stale_tx,
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), stale_rx)
                .await
                .unwrap()
                .unwrap(),
            tools::HostCancelOutcome::StaleOrIdle
        );

        let (ct_tx, ct_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::CancelTurn {
                expected_turn_id: Some("guidance-2".into()),
                respond_to: ct_tx,
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), ct_rx)
                .await
                .unwrap()
                .unwrap(),
            tools::HostCancelOutcome::Confirmed
        );
        assert!(
            !permit_alive.load(Ordering::SeqCst),
            "CancelTurn on queued guidance-2 during holding_release must release permit"
        );
        assert!(
            drainer
                .finished
                .lock()
                .unwrap()
                .iter()
                .any(|(id, out, allow)| id == "guidance-2"
                    && *out == TurnOutcome::Cancelled
                    && !*allow),
            "CancelTurn on guidance-2 must notify drainer: {:?}",
            drainer.finished.lock().unwrap()
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut saw_before_start = false;
            while !saw_before_start {
                let ev = ev_rx.recv().await.unwrap();
                match &ev {
                    SessionEvent::PromptCompletedBeforeStart {
                        prompt_id,
                        outcome: TurnOutcome::Cancelled,
                        ..
                    } if prompt_id == "guidance-2" => {
                        saw_before_start = true;
                    }
                    SessionEvent::PromptQueueState { queued, .. } => {
                        latest_queue = queued.iter().map(|q| q.prompt_id.clone()).collect();
                    }
                    _ => {}
                }
                if let Some(tok) = ev_rx.last_write_token() {
                    ev_rx.finish_write_token(tok);
                } else {
                    ev_rx.finish_write();
                }
            }
        })
        .await
        .expect("guidance-2 must emit PromptCompletedBeforeStart(Cancelled)");
        assert_eq!(latest_queue, vec!["user-q2".to_string()]);

        cmd_tx
            .send(SessionCommand::ReleaseTurn {
                prompt_id: "turn-2".into(),
            })
            .unwrap();
        let drain_bg = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if let Some(tok) = ev_rx.last_write_token() {
                    ev_rx.finish_write_token(tok);
                } else {
                    ev_rx.finish_write();
                }
                if let SessionEvent::TurnEnded { prompt_id, .. } = ev {
                    let _ = cmd_tx.send(SessionCommand::ReleaseTurn { prompt_id });
                }
            }
            cmd_tx
        });
        let out_q2 = tokio::time::timeout(std::time::Duration::from_secs(5), q2_rx)
            .await
            .expect("user-q2 must run after ReleaseTurn when resume_queue_after_cancel=true")
            .unwrap();
        assert_eq!(
            out_q2,
            TurnOutcome::Completed {
                final_text: "user-q2-done".into()
            }
        );

        let all_reqs = probe.captured_requests();
        assert_eq!(all_reqs.len(), 4);
        let saw_cancelled_guidance = all_reqs.iter().any(|req| {
            req.items.iter().any(|item| match item {
                protocol::ConversationItem::User(u) => {
                    u.content.contains("cancelled guidance 1")
                        || u.content.contains("cancelled guidance 2")
                }
                _ => false,
            })
        });
        assert!(
            !saw_cancelled_guidance,
            "cancelled approval guidance must NEVER execute after ReleaseTurn: {all_reqs:?}"
        );

        drain_bg.abort();
        let _ = drain_bg.await;
        drop(actor_task);
    }
}
