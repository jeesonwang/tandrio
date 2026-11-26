use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent::Agent;
use mcp::McpServerConfig;
use protocol::{AuthScheme, ImageSpan, InvocationOutcome};
use skills::SkillCatalog;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::commands::{
    merge_pending_transition, FollowUpRoute, PendingTurnTransition, RestoredQueueItem, SteerLease,
    SteerPayload, SteerResolveReason, TurnKey,
};
use super::compact::{compact_chat, CompactFailKind, CompactOutcome, SessionOperationGuard};
use super::rewind_cmd::run_rewind;
use super::route_bind::{
    bind_recorded_route, clamp_retained_thinking, in_effect_endpoint, last_route,
    memory_from_parts, publish_effort_level, publish_in_effect, publish_live,
    thinking_for_snapshot, RouteBind, RouteMemoryState,
};
use super::steer::await_inject_pause;
use super::turn::{spawn_turn_supervisor, TurnFinished, TurnStart};
use super::{
    ExtensionOperationKind, ExtensionServerStatus, ForkSnapshot, LiveRouteConfig, QueuedKind,
    QueuedPromptView, RewindReport, RouteCatalogOrigins, RouteConfigSnapshot, RouteOriginBinding,
    RouteSnapshot, RunningTurn, SessionCommand, SessionEvent, SessionHub, SessionOperation,
    SessionStopHook, ShutdownTestHold, SubagentAcceptSendHold, SubagentTaintTestHold, TurnCtx,
    TurnOutcome, TurnRequest,
};
use crate::subagents::{
    default_child_role, definition_fingerprint, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    CredentialRef, PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings,
    PersistedSessionPolicy, ProviderOrigin, SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};

const EXTENSION_BUSY: &str = "busy";

struct QueuedPrompt {
    prompt_id: String,
    request: TurnRequest,
    respond_to: oneshot::Sender<TurnOutcome>,
    inject_target: Option<TurnKey>,
    lease_id: Option<u64>,
}

struct CancelEpisode {
    quiet: bool,
    drained: bool,
    restore: Vec<RestoredQueueItem>,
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
    cancel: CancellationToken,
    respond_to: oneshot::Sender<Result<(), String>>,
    pending_result: Option<Result<Arc<SkillCatalog>, String>>,
}

pub(crate) struct SessionActor {
    // Agent definition and tool configuration owned by this session.
    agent: Agent,
    // Shared context used to execute conversation turns.
    turn_ctx: TurnCtx,
    // The turn currently running, if any.
    running: Option<RunningTurn>,
    // Prompts submitted while a turn is already running.
    queued: VecDeque<QueuedPrompt>,
    // When Some, skip drip-feed until this queued id is saved, aborted, or dropped.
    queue_edit_hold: Option<String>,
    // Open from a drop_queue cancel until its oneshots are sent. Presence is the cutoff.
    cancel_episode: Option<CancelEpisode>,
    // Receives commands sent to the session actor.
    mailbox: mpsc::UnboundedReceiver<SessionCommand>,
    // Pulled from the mailbox while a cancel ack is still unsent. Run after that ack.
    deferred: VecDeque<SessionCommand>,
    // Sends commands back to this actor (extension completion).
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    // Sends notifications when a turn supervisor finishes.
    finished_tx: mpsc::UnboundedSender<TurnFinished>,
    // Receives turn completion notifications from supervisors.
    finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
    epoch: u64,
    extension_op: Option<InFlightExtension>,
    skills_reload: Option<InFlightSkillsReload>,
    next_turn_generation: u64,
    next_lease_id: u64,
    active_leases: HashMap<u64, TurnKey>,
    delete_reply: Option<oneshot::Sender<Result<(), String>>>,
    exit_after_transition: bool,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    reload_seed: Option<PersistedChildConfig>,
    origins: SubagentOrigins,
    root_wait_bounds: tools::WaitBounds,
    root_max_resident_subagents: usize,
    catalog_provider_origins: BTreeMap<String, ProviderOrigin>,
    startup_provider_origin: Option<ProviderOrigin>,
    live_config: Option<LiveRouteConfig>,
    shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
    shutdown_hold_epoch: Arc<AtomicU64>,
    fired_hold_epoch: Option<(u64, Option<String>)>,
    subagent_taint_hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
    accept_send_hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
    hub: SessionHub,
    shutdown_replies: Vec<oneshot::Sender<Result<(), String>>>,
    shutdown_with_report_replies: Vec<oneshot::Sender<Result<tools::ShutdownCleanupReport, String>>>,
    shutdown_finished: bool,
    local_teardown_done: bool,
    shutdown_report: Option<Result<tools::ShutdownCleanupReport, String>>,
    task_event_rx: mpsc::UnboundedReceiver<tools::TaskLifecycleEvent>,
    coordinator: Arc<Mutex<super::tasks::SessionTaskCoordinator>>,
    max_turns_exhausted: bool,
    task_turn_ids: HashMap<String, Option<String>>,
    active_turn_for_drop: Option<String>,
}

impl SessionActor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        agent: Agent,
        turn_ctx: TurnCtx,
        mailbox: mpsc::UnboundedReceiver<SessionCommand>,
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        finished_tx: mpsc::UnboundedSender<TurnFinished>,
        finished_rx: mpsc::UnboundedReceiver<TurnFinished>,
        mcp_servers: BTreeMap<String, McpServerConfig>,
        reload_seed: Option<PersistedChildConfig>,
        origins: SubagentOrigins,
        shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
        subagent_taint_hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
        accept_send_hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
        hub: SessionHub,
        task_event_rx: mpsc::UnboundedReceiver<tools::TaskLifecycleEvent>,
    ) -> Self {
        let catalog_provider_origins = origins.providers.clone();
        let startup_provider_origin = turn_ctx
            .startup_route
            .as_ref()
            .and_then(|route| origins.providers.get(&route.route_name).cloned());
        let coordinator = Arc::clone(&turn_ctx.tasks_coordinator);
        let mut actor = Self {
            agent,
            turn_ctx,
            running: None,
            queued: VecDeque::new(),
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
            shutdown_test_hold,
            shutdown_hold_epoch: Arc::new(AtomicU64::new(0)),
            fired_hold_epoch: None,
            subagent_taint_hold,
            accept_send_hold,
            hub,
            shutdown_replies: Vec::new(),
            shutdown_with_report_replies: Vec::new(),
            shutdown_finished: false,
            local_teardown_done: false,
            shutdown_report: None,
            task_event_rx,
            coordinator,
            max_turns_exhausted: false,
            task_turn_ids: HashMap::new(),
            active_turn_for_drop: None,
        };
        actor.prime_initialize();
        actor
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

    pub(crate) fn with_shutdown_hold_epoch(mut self, epoch: Arc<AtomicU64>) -> Self {
        self.shutdown_hold_epoch = epoch;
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
                    session_id,
                    task_id: start.id,
                    tool_call_id: start.tool_call_id,
                    command: tools::clamp_display_text(&start.command, 4096),
                    description: start.description.map(|text| tools::clamp_display_text(&text, 4096)),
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
                let label = complete
                    .snapshot
                    .description
                    .clone()
                    .unwrap_or_else(|| complete.snapshot.command.clone());
                let label = tools::clamp_display_text(&label, 4096);
                let termination = complete
                    .snapshot
                    .termination
                    .unwrap_or(tools::TerminationReason::Unknown);
                let duration_ms = complete
                    .snapshot
                    .finished_at_ms
                    .unwrap_or(complete.snapshot.started_at_ms)
                    .saturating_sub(complete.snapshot.started_at_ms);
                let summary = format!("{}: {:?}", label, termination);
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
            tools::TaskLifecycleEvent::ForegroundSpawned { call_id } => {
                let _ = self
                    .turn_ctx
                    .events
                    .send(SessionEvent::ForegroundBashSpawned { call_id });
            }
            tools::TaskLifecycleEvent::ForegroundCleared { call_id } => {
                let _ = self
                    .turn_ctx
                    .events
                    .send(SessionEvent::ForegroundBashCleared { call_id });
            }
        }
    }

    fn handle_task_event_sync(&mut self, event: tools::TaskLifecycleEvent) {
        self.forward_task_lifecycle_event(event.clone());
        match event {
            tools::TaskLifecycleEvent::Started(start) => {
                let current_prompt_index = self
                    .running
                    .as_ref()
                    .and_then(|_run| self.turn_ctx.change_turn.lock().unwrap().parse::<u64>().ok());
                let in_synthetic_wake = self
                    .running
                    .as_ref()
                    .is_some_and(|run| run.is_synthetic_wake);
                self.coordinator.lock().unwrap().on_task_started(
                    start,
                    current_prompt_index,
                    in_synthetic_wake,
                );
            }
            tools::TaskLifecycleEvent::Completed(complete) => {
                self.coordinator.lock().unwrap().on_task_completed(complete);
            }
            tools::TaskLifecycleEvent::ForegroundSpawned { .. }
            | tools::TaskLifecycleEvent::ForegroundCleared { .. } => {}
        }
    }

    fn drain_task_events(&mut self) {
        while let Ok(event) = self.task_event_rx.try_recv() {
            self.handle_task_event_sync(event);
        }
    }

    async fn handle_task_event(&mut self, event: tools::TaskLifecycleEvent) {
        self.handle_task_event_sync(event);
        self.maybe_trigger_synthetic_wake().await;
    }

    fn publish_queue_state(&self) {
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
        self.hub.parent_input.set_pending(parent_input_pending);
        let _ = self.turn_ctx.events.send(SessionEvent::PromptQueueState {
            running_prompt_id,
            running_key,
            queued,
        });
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
        self.active_leases.values().any(|target| target == key)
            || self.queued.iter().any(|prompt| {
                prompt.lease_id.is_some() && prompt.inject_target.as_ref() == Some(key)
            })
    }

    fn has_active_lease_for_running(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|run| self.has_active_lease_for_key(&run.key))
    }

    fn clear_target(&mut self, target: &TurnKey) {
        for prompt in &mut self.queued {
            if prompt.inject_target.as_ref() == Some(target) {
                prompt.inject_target = None;
            }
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
            run.cancel.cancel();
            if let Ok(guard) = self.turn_ctx.current_request_id.lock() {
                if let Some(request_id) = guard.as_ref() {
                    self.turn_ctx.sampler.cancel(request_id);
                }
            }
            self.turn_ctx.bridge.kill_foreground_bash();
        }
        self.cancel_skills_reload();
    }

    async fn handle_prompt(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        route: FollowUpRoute,
        respond_to: oneshot::Sender<TurnOutcome>,
        start_if_idle: bool,
    ) {
        self.coordinator.lock().unwrap().set_auto_wake_suppressed(false);
        if self.cancel_episode.is_some() {
            self.capture_submit_during_episode(prompt_id, text, image_spans, respond_to);
            return;
        }
        let inject_target = match route {
            FollowUpRoute::Queue => None,
            FollowUpRoute::SteerCurrent { expected_target } => self
                .admit_steer_target(&expected_target)
                .then_some(expected_target),
        };
        let request = TurnRequest::Prompt { text, image_spans };
        if self.running.is_some() || !start_if_idle {
            self.enqueue_prompt(prompt_id, request, respond_to, inject_target);
            return;
        }
        if self.start_turn(prompt_id, request, respond_to).await {
            self.publish_queue_state();
        }
    }

    fn queue_steer(&mut self, prompt_id: String, expected_target: TurnKey) {
        if !self.admit_steer_target(&expected_target) {
            return;
        }
        let Some(row) = self
            .queued
            .iter_mut()
            .find(|prompt| prompt.prompt_id == prompt_id)
        else {
            return;
        };
        if !is_user_queued(row) || row.lease_id.is_some() || row.inject_target.is_some() {
            return;
        }
        row.inject_target = Some(expected_target);
        self.publish_queue_state();
    }

    fn lease_pending_steers(
        &mut self,
        target: TurnKey,
        respond_to: oneshot::Sender<Option<SteerLease>>,
        allow: bool,
        close_if_empty: bool,
    ) {
        if !allow || !self.admit_steer_target(&target) {
            if close_if_empty {
                self.close_injection(&target);
            }
            let _ = respond_to.send(None);
            return;
        }
        let lease_id = self.next_lease_id;
        self.next_lease_id = self.next_lease_id.saturating_add(1);
        let mut items = Vec::new();
        for row in &mut self.queued {
            if row.inject_target.as_ref() == Some(&target)
                && row.lease_id.is_none()
                && self.queue_edit_hold.as_deref() != Some(row.prompt_id.as_str())
            {
                row.lease_id = Some(lease_id);
                items.push(SteerPayload {
                    prompt_id: row.prompt_id.clone(),
                    text: queued_text(row),
                    image_spans: queued_image_spans(row),
                });
            }
        }
        if items.is_empty() {
            if close_if_empty {
                self.close_injection(&target);
            }
            let _ = respond_to.send(Some(SteerLease {
                lease_id,
                target,
                items,
            }));
            return;
        }
        self.active_leases.insert(lease_id, target.clone());
        self.publish_queue_state();
        let _ = respond_to.send(Some(SteerLease {
            lease_id,
            target,
            items,
        }));
    }

    async fn resolve_steer_lease(
        &mut self,
        lease_id: u64,
        persisted_prompt_ids: Vec<String>,
        _reason: SteerResolveReason,
    ) -> bool {
        let Some(target) = self.active_leases.remove(&lease_id) else {
            return false;
        };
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
                let text = queued_text(&row);
                let _ = self.turn_ctx.events.send(SessionEvent::PromptSteered {
                    prompt_id: row.prompt_id.clone(),
                    text,
                });
                let _ = row.respond_to.send(TurnOutcome::Steered {
                    target_prompt_id: target_prompt_id.clone(),
                });
            } else {
                index += 1;
            }
        }
        let pending = self
            .running
            .as_ref()
            .filter(|run| run.key == target)
            .and_then(|run| run.pending.clone());
        for row in &mut self.queued {
            if row.lease_id == Some(lease_id) {
                row.lease_id = None;
                if pending.is_none() {
                    row.inject_target = None;
                }
            }
        }
        if self.has_active_lease_for_key(&target) {
            self.publish_queue_state();
            return false;
        }
        self.apply_resolved_target(&target);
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
                self.clear_target(target);
            }
            Some(PendingTurnTransition::Cancel {
                drop_queue: false, ..
            })
            | Some(PendingTurnTransition::Finish)
            | Some(PendingTurnTransition::TerminalError) => {
                self.clear_target(target);
            }
            None => {}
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

    fn settle_dropped_queued_turn(&mut self, queued: QueuedPrompt, outcome: TurnOutcome) {
        if let TurnRequest::AgentWake {
            turn_id,
            execution_permit,
            ..
        } = queued.request
        {
            let settled = Self::reject_steered_turn_ended(outcome.clone());
            if let Some(taint) = &self.turn_ctx.caller_taint {
                taint.note_turn_finished(&turn_id);
            }
            let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
                prompt_id: turn_id.clone(),
                outcome: settled.clone(),
            });
            self.emit_turn_ended_hook(&turn_id, &settled);
            if let Some(drainer) = &self.turn_ctx.inbox_drainer {
                let _ = drainer.on_turn_finished_and_claim_next(&turn_id, &settled, false);
            }
            drop(execution_permit);
        }
        let _ = queued.respond_to.send(outcome);
    }

    fn complete_queued(&mut self, queued: QueuedPrompt, outcome: TurnOutcome) {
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
        for queued in drained {
            if is_user_queued(&queued) {
                restored.push(RestoredQueueItem {
                    prompt_id: queued.prompt_id.clone(),
                    text: queued_text(&queued),
                    image_spans: queued_image_spans(&queued),
                });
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
                    ..
                } => {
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
    ) {
        self.absorb_mailbox_submits_during_episode();
        let restored = self.finish_cancel_episode();
        for ack in acks.drain(..) {
            let _ = ack.send(restored.clone());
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

    async fn start_turn(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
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
        self.start_turn_input(
            prompt_id,
            TurnStart {
                request,
                persisted_prompt_index: None,
            },
            respond_to,
        )
    }

    fn start_turn_input(
        &mut self,
        prompt_id: String,
        start_input: TurnStart,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) -> bool {
        let request = &start_input.request;
        if self.turn_ctx.sampling_blocked {
            let _ = respond_to.send(TurnOutcome::Error {
                message: "model switch failed".into(),
            });
            self.fail_blocked_queue();
            return false;
        }
        if !turn_request_spans_ok(request) {
            let _ = respond_to.send(TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            });
            return false;
        }
        let is_synthetic_wake = matches!(
            request,
            TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. }
        );
        let is_root_bg_wake = matches!(request, TurnRequest::BackgroundWake)
            && self
                .turn_ctx
                .caller_taint
                .as_ref()
                .is_some_and(|t| t.is_root());
        let execution_permit = match request {
            TurnRequest::AgentWake {
                execution_permit, ..
            } => execution_permit.clone(),
            _ => None,
        };
        if !is_synthetic_wake {
            let (text, skill_name) = match request {
                TurnRequest::Prompt { text, .. } => (text.clone(), None),
                TurnRequest::Skill {
                    name,
                    original_input,
                    ..
                } => (original_input.clone(), Some(name.clone())),
                TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => {
                    (String::new(), None)
                }
            };
            let _ = self.turn_ctx.events.send(SessionEvent::PromptStarted {
                prompt_id: prompt_id.clone(),
                text,
                skill_name,
            });
        }
        if let Some(hook) = self
            .hub
            .prompt_started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            hook(&prompt_id);
        }
        if let Ok(mut turn) = self.turn_ctx.current_turn_id.lock() {
            *turn = Some(prompt_id.clone());
        }
        self.active_turn_for_drop = Some(prompt_id.clone());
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
        let generation = self.next_turn_generation;
        self.next_turn_generation = self.next_turn_generation.saturating_add(1);
        let key = TurnKey {
            prompt_id: prompt_id.clone(),
            generation,
        };
        let cancel = CancellationToken::new();
        let (start_tx, start_rx) = oneshot::channel();
        let (supervisor_join, worker_abort) = spawn_turn_supervisor(
            prompt_id.clone(),
            key.clone(),
            start_input,
            cancel.clone(),
            self.finished_tx.clone(),
            self.turn_ctx.clone(),
            start_rx,
        );
        self.running = Some(RunningTurn {
            prompt_id,
            key,
            prompt_reply: Some(respond_to),
            cancel,
            supervisor_join,
            worker_abort,
            cancel_acks: Vec::new(),
            admission_open: true,
            injection_closed: false,
            pending: None,
            finished_outcome: None,
            is_synthetic_wake,
            execution_permit,
        });
        let _ = start_tx.send(());
        true
    }

    async fn start_next_queued(&mut self) {
        if self.turn_ctx.sampling_blocked {
            self.fail_blocked_queue();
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
        self.start_turn(next.prompt_id, next.request, next.respond_to).await;
    }

    async fn maybe_start_next(&mut self) {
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

    async fn flush_idle_agent_inbox(&self) -> Result<(), String> {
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
        self.coordinator.lock().unwrap().set_auto_wake_suppressed(false);
        flush_pending_task_notices(
            &self.coordinator,
            &self.turn_ctx.chat,
            &self.turn_ctx.bridge.tasks,
            &self.turn_ctx.events,
        )
        .await;
    }

    async fn maybe_trigger_synthetic_wake(&mut self) {
        if self.running.is_some()
            || !self.queued.is_empty()
            || self.queue_edit_hold.is_some()
            || self.cancel_episode.is_some()
            || self.exit_after_transition
            || self.shutdown_finished
            || self.local_teardown_done
            || !self.shutdown_replies.is_empty()
            || !self.turn_ctx.background_task_auto_wake
            || self.max_turns_exhausted()
        {
            return;
        }

        self.drain_task_events();
        if !self.coordinator.lock().unwrap().has_pending_for_wake() {
            return;
        }

        let reservation = self.coordinator.lock().unwrap().reserve_next_batch(
            super::tasks::DEFAULT_MAX_NOTICE_ENTRIES,
            super::tasks::DEFAULT_MAX_NOTICE_BYTES,
        );
        let Some((draft, task_ids)) = reservation else {
            return;
        };
        let delivery_id = draft.delivery_id.clone();
        match self.turn_ctx.chat.append_background_task_notice(draft).await {
            Ok(receipt) => {
                let mut anchor = self.coordinator.lock().unwrap().last_committed_prompt_index();
                if anchor.is_none() {
                    anchor = match self.turn_ctx.chat.items().await {
                        Ok(items) => chat::rewind::indexed_prompt_indices(&items).last().copied(),
                        Err(_) => chat::rewind::load_points(&self.turn_ctx.rewind.points_path())
                            .await
                            .ok()
                            .and_then(|pts| pts.last().map(|point| point.prompt_index)),
                    };
                    if let Some(idx) = anchor {
                        self.coordinator
                            .lock()
                            .unwrap()
                            .set_last_committed_prompt_index(Some(idx));
                    }
                }
                self.coordinator.lock().unwrap().commit_batch_delivered(
                    &task_ids,
                    &delivery_id,
                    receipt.notice_seq,
                    anchor,
                    &self.turn_ctx.bridge.tasks,
                );
                let turn_id = format!("wake-{}", uuid::Uuid::now_v7());
                let _ = self.turn_ctx.events.send(SessionEvent::BackgroundWakeStarted {
                    turn_id: turn_id.clone(),
                    task_ids,
                });
                let (dummy_tx, _) = oneshot::channel();
                self.start_turn_input(
                    turn_id,
                    TurnStart {
                        request: TurnRequest::BackgroundWake,
                        persisted_prompt_index: anchor,
                    },
                    dummy_tx,
                );
                self.publish_queue_state();
            }
            Err(err) => {
                self.coordinator.lock().unwrap().rollback_reservation(&task_ids, &delivery_id);
                let _ = self.turn_ctx.events.send(SessionEvent::Error {
                    message: format!("failed to append background task notice: {err}"),
                });
            }
        }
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

    fn enqueue_prompt(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
        inject_target: Option<TurnKey>,
    ) -> bool {
        if !turn_request_spans_ok(&request) {
            let _ = respond_to.send(TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            });
            return false;
        }
        if is_user_queued_request(&request) {
            let preview = match &request {
                TurnRequest::Prompt { text, .. } => first_line_truncated(text, 80),
                TurnRequest::Skill { original_input, .. } => {
                    first_line_truncated(original_input, 80)
                }
                TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => String::new(),
            };
            let _ = self.turn_ctx.events.send(SessionEvent::PromptQueued {
                prompt_id: prompt_id.clone(),
                preview,
            });
        }
        let is_agent_wake = matches!(request, TurnRequest::AgentWake { .. });
        let prompt = QueuedPrompt {
            prompt_id,
            request,
            respond_to,
            inject_target,
            lease_id: None,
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

    fn take_queued(&mut self, prompt_id: &str) -> Option<QueuedPrompt> {
        let idx = self
            .queued
            .iter()
            .position(|prompt| prompt.prompt_id == prompt_id)?;
        let taken = self.queued.remove(idx);
        if self.queue_edit_hold.as_deref() == Some(prompt_id) {
            self.queue_edit_hold = None;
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
        if self.running.is_some() {
            self.close_admission();
            self.merge_running_pending(PendingTurnTransition::QueueSendNow {
                prompt_id: prompt_id.clone(),
            });
            if !self.has_active_lease_for_running() {
                self.apply_pending_send_now_order();
            }
            let (tx, _rx) = oneshot::channel();
            self.cancel_running(tx);
        } else if start_if_idle {
            self.move_queued_to_front(&prompt_id);
            self.start_next_queued().await;
            self.publish_queue_state();
        }
    }

    fn queue_begin_edit(&mut self, prompt_id: String) {
        let exists = self
            .queued
            .iter()
            .any(|prompt| prompt.prompt_id == prompt_id && is_user_queued(prompt));
        if exists && !self.row_is_leased(&prompt_id) {
            self.queue_edit_hold = Some(prompt_id);
        }
    }

    async fn queue_abort_edit(&mut self, drain: bool) {
        self.queue_edit_hold = None;
        if drain {
            self.maybe_start_next().await;
        }
        self.publish_queue_state();
    }

    async fn queue_edit(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        drain: bool,
    ) {
        if text.trim().is_empty() {
            return;
        }
        if protocol::validate_image_spans(&text, &image_spans).is_err() {
            let _ = self.turn_ctx.events.send(SessionEvent::Notice {
                text: "image attachment state invalid".into(),
            });
            return;
        }
        if self.row_is_leased(&prompt_id) {
            if self.queue_edit_hold.as_deref() == Some(prompt_id.as_str()) {
                self.queue_edit_hold = None;
            }
            let _ = self.turn_ctx.events.send(SessionEvent::Notice {
                text: "queued prompt was steered before the edit could be saved".into(),
            });
            self.maybe_start_next().await;
            self.publish_queue_state();
            return;
        }
        let Some(row) = self
            .queued
            .iter_mut()
            .find(|prompt| prompt.prompt_id == prompt_id && is_user_queued(prompt))
        else {
            let released_hold = self.queue_edit_hold.as_deref() == Some(prompt_id.as_str());
            if released_hold {
                self.queue_edit_hold = None;
            }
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
            } => {
                *existing = text;
                *spans = image_spans;
            }
            TurnRequest::Skill {
                name,
                args,
                original_input,
                image_spans: spans,
            } => {
                let command_text = strip_image_spans(&text, &image_spans);
                *args = edited_skill_args(name, &command_text);
                *original_input = text;
                *spans = image_spans;
            }
            TurnRequest::BackgroundWake | TurnRequest::AgentWake { .. } => {}
        }
        self.publish_queue_state();
        self.queue_edit_hold = None;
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
            self.clear_target(&key);
        }
        self.publish_queue_state();
    }

    fn handle_cancel(
        &mut self,
        drop_queue: bool,
        quiet_drop: bool,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
    ) {
        self.coordinator.lock().unwrap().set_auto_wake_suppressed(true);
        let quiet_drop = drop_queue && quiet_drop;
        if !drop_queue {
            self.queue_edit_hold = None;
        }
        if self.running.is_none() {
            if drop_queue {
                self.begin_cancel_episode(quiet_drop);
                self.drain_cancel_episode(quiet_drop);
                self.publish_queue_state();
                self.cancel_extension_op();
                self.cancel_skills_reload();
                let _ = respond_to.send(self.finish_cancel_episode());
            } else {
                self.publish_queue_state();
                self.cancel_extension_op();
                self.cancel_skills_reload();
                let _ = respond_to.send(Vec::new());
            }
            return;
        }
        self.close_admission();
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
            if let Some(key) = self.running.as_ref().map(|run| run.key.clone()) {
                self.clear_target(&key);
            }
        }
        self.cancel_running(respond_to);
    }

    fn cancel_running(&mut self, respond_to: oneshot::Sender<Vec<RestoredQueueItem>>) {
        if let Some(run) = self.running.as_mut() {
            run.cancel.cancel();
            if let Some(id) = self.turn_ctx.current_request_id.lock().unwrap().clone() {
                self.turn_ctx.sampler.cancel(&id);
            }
            self.turn_ctx.bridge.kill_foreground_bash();
            run.cancel_acks.push(respond_to);
        } else {
            self.cancel_extension_op();
            self.cancel_skills_reload();
            let _ = respond_to.send(Vec::new());
            return;
        }
        self.cancel_skills_reload();
    }

    async fn handle_turn_finished(&mut self, prompt_id: String, outcome: TurnOutcome) -> bool {
        let Some(run) = self.running.as_mut() else {
            return false;
        };
        if run.prompt_id != prompt_id {
            return false;
        }
        self.close_admission();
        let kind = if matches!(outcome, TurnOutcome::Error { .. }) {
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

    async fn complete_running_turn(&mut self) -> bool {
        // Started events queued by this turn must retain its prompt anchor.
        self.drain_task_events();
        let Some(mut run) = self.running.take() else {
            return false;
        };
        let old_permit = run.execution_permit.take();
        if let Ok(mut turn) = self.turn_ctx.current_turn_id.lock() {
            if turn.as_deref() == Some(run.prompt_id.as_str()) {
                *turn = None;
            }
        }
        if let Some(taint) = &self.turn_ctx.caller_taint {
            taint.note_turn_finished(&run.prompt_id);
        }
        let pending = run.pending.unwrap_or(PendingTurnTransition::Finish);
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
                self.clear_target(&run.key);
            }
            PendingTurnTransition::Cancel {
                drop_queue: false, ..
            }
            | PendingTurnTransition::Finish
            | PendingTurnTransition::TerminalError => {
                self.clear_target(&run.key);
            }
        }
        let outcome = Self::reject_steered_turn_ended(
            run.finished_outcome
                .take()
                .unwrap_or(TurnOutcome::Cancelled),
        );
        self.turn_ctx.emit_usage().await;
        await_inject_pause(&self.turn_ctx, |pause| pause.after_usage.clone()).await;
        let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
            prompt_id: run.prompt_id.clone(),
            outcome: outcome.clone(),
        });
        if matches!(outcome, TurnOutcome::MaxTurnsReached { .. }) {
            self.max_turns_exhausted = true;
        }
        if let Some(reply) = run.prompt_reply.take() {
            let _ = reply.send(outcome.clone());
        }
        self.ack_finished_cancel_episode(&mut run.cancel_acks);
        let allow_chain = !self.exit_after_transition
            && !self.turn_ctx.sampling_blocked
            && self.queue_edit_hold.is_none()
            && self.queued.is_empty()
            && match &pending {
                PendingTurnTransition::Shutdown
                | PendingTurnTransition::Delete
                | PendingTurnTransition::QueueSendNow { .. } => false,
                PendingTurnTransition::Cancel { drop_queue, .. } => {
                    !*drop_queue && self.turn_ctx.resume_queue_after_cancel
                }
                PendingTurnTransition::Finish | PendingTurnTransition::TerminalError => true,
            };
        self.emit_turn_ended_hook(&run.prompt_id, &outcome);
        let chained_next = self.turn_ctx.inbox_drainer.as_ref().and_then(|drainer| {
            drainer.on_turn_finished_and_claim_next(&run.prompt_id, &outcome, allow_chain)
        });
        if self.active_turn_for_drop.as_deref() == Some(run.prompt_id.as_str()) {
            self.active_turn_for_drop = None;
        }
        if matches!(
            pending,
            PendingTurnTransition::Shutdown | PendingTurnTransition::Delete
        ) || self.exit_after_transition
        {
            drop(old_permit);
            return self.shutdown_session().await;
        }
        self.flush_pending_skills_reload();
        if let Some(next) = chained_next {
            self.drain_task_events();
            let (dummy_tx, _) = oneshot::channel();
            let turn_id = next.turn_id.clone();
            self.start_turn_input(
                turn_id,
                TurnStart {
                    request: TurnRequest::AgentWake {
                        turn_id: next.turn_id,
                        origin_message_id: next.origin_message_id,
                        execution_permit: next.execution_permit,
                    },
                    persisted_prompt_index: None,
                },
                dummy_tx,
            );
            drop(old_permit);
            self.publish_queue_state();
            return false;
        }
        drop(old_permit);
        match pending {
            PendingTurnTransition::QueueSendNow { .. } => {
                self.start_next_queued().await;
            }
            PendingTurnTransition::Cancel {
                drop_queue: false, ..
            } => {
                if self.turn_ctx.resume_queue_after_cancel {
                    self.maybe_start_next().await;
                }
            }
            PendingTurnTransition::Cancel {
                drop_queue: true, ..
            } => {}
            PendingTurnTransition::Finish | PendingTurnTransition::TerminalError => {
                self.maybe_start_next().await;
            }
            PendingTurnTransition::Shutdown | PendingTurnTransition::Delete => {}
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
        if self.has_active_lease_for_running() {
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
        if let Some(taint) = &self.turn_ctx.caller_taint {
            taint.note_turn_finished(&run.prompt_id);
        }
        run.cancel.cancel();
        if let Ok(guard) = self.turn_ctx.current_request_id.lock() {
            if let Some(request_id) = guard.as_ref() {
                self.turn_ctx.sampler.cancel(request_id);
            }
        }
        self.turn_ctx.bridge.kill_foreground_bash();
        let defer_abort = self.active_leases.values().any(|target| *target == run.key);
        if !defer_abort {
            run.worker_abort.abort();
            run.supervisor_join.abort();
        }
        let _ = run.supervisor_join.await;
        let _ = self.turn_ctx.rewind.finalize().await;
        let outcome = TurnOutcome::Error {
            message: super::SHUTDOWN_TURN_ERROR.into(),
        };
        self.turn_ctx.emit_usage().await;
        let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
            prompt_id: run.prompt_id.clone(),
            outcome: outcome.clone(),
        });
        if let Some(reply) = run.prompt_reply.take() {
            let _ = reply.send(outcome.clone());
        }
        self.ack_finished_cancel_episode(&mut run.cancel_acks);
        self.emit_turn_ended_hook(&run.prompt_id, &outcome);
        if let Some(drainer) = &self.turn_ctx.inbox_drainer {
            let _ = drainer.on_turn_finished_and_claim_next(&run.prompt_id, &outcome, false);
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

    async fn answer_fork_snapshot(&self, respond_to: oneshot::Sender<Result<ForkSnapshot, String>>) {
        let is_mid_turn = self.running.is_some();
        let session_path = self.turn_ctx.chat.path();
        let child_config = match self.child_snapshot() {
            Ok(cfg) => cfg,
            Err(err) => {
                let _ = respond_to.send(Err(err));
                return;
            }
        };
        match self.turn_ctx.chat.items().await {
            Ok(items) => {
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
                    items,
                    is_mid_turn,
                    session_path,
                    child_config,
                    origins,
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
        // Atomically claim and acknowledge acceptance before mutating SessionActor state so
        // concurrent `oneshot::Receiver::close()` can never race behind turn creation without
        // blocking `DrainAgentInbox` on any `.await` (sampling_blocked is false and
        // `TurnRequest::AgentWake` spans are always valid, so start/enqueue cannot fail).
        if accept.send(Ok(turn_id.clone())).is_err() {
            return;
        }
        let request = TurnRequest::AgentWake {
            turn_id: turn_id.clone(),
            origin_message_id,
            execution_permit,
        };
        let (dummy_tx, _) = oneshot::channel();
        if !nested_busy
            && self.running.is_none()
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
            let hold = self
                .subagent_taint_hold
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(hold) = hold {
                hold.started.notify_one();
                tokio::select! {
                    _ = hold.release.notified() => {}
                    _ = respond_to.closed() => return,
                }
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
        self.turn_ctx
            .rewind
            .clear_open_subagent_taint_unless_epoch(target_checkpoint, preserve, max_epoch);
        let _ = respond_to.send(Ok(0));
    }

    fn notify_subagent_accept_for_test(&self) {
        let hold = self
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

    async fn deliver_subagent_accept(
        &self,
        accept: oneshot::Sender<Result<String, String>>,
        accepted_id: String,
        hold: Option<SubagentAcceptSendHold>,
    ) -> bool {
        let sent = if let Some(hold) = hold {
            let sent = accept.send(Ok(accepted_id)).is_ok();
            hold.sent.notify_one();
            if sent {
                if let Some(after) = hold.after_sent {
                    let release = after.release.notified();
                    tokio::pin!(release);
                    after.started.notify_one();
                    release.await;
                }
            }
            sent
        } else {
            accept.send(Ok(accepted_id)).is_ok()
        };
        if sent {
            self.notify_subagent_accept_for_test();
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
        if self.shutdown_finished || self.exit_after_transition {
            let _ = accept.send(Err("session shut down".into()));
            let _ = respond_to.send(TurnOutcome::Cancelled);
            return;
        }
        if self.cancel_episode.is_some() {
            Self::finish_cancelled_subagent_submit(accept, respond_to);
            return;
        }
        if start_if_idle && self.turn_ctx.sampling_blocked && self.running.is_none() {
            let _ = accept.send(Err("route is not sampleable".into()));
            let _ = respond_to.send(TurnOutcome::Error {
                message: "model switch failed".into(),
            });
            return;
        }
        if !turn_request_spans_ok(&request) {
            let _ = accept.send(Err("image attachment state invalid".into()));
            let _ = respond_to.send(TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            });
            return;
        }
        let inject_target = match route {
            FollowUpRoute::Queue => None,
            FollowUpRoute::SteerCurrent { expected_target } => self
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
        let hold = self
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
        if accept.is_closed() {
            if let Some(hold) = &hold {
                hold.sent.notify_one();
            }
            Self::finish_cancelled_subagent_submit(accept, respond_to);
            return;
        }
        // Only idle input can be appended without changing queue/steer ordering.
        // New and reloaded children enter through this path before MCP preparation.
        let registered = if self.running.is_none() && start_if_idle {
            if let Err(message) = self.flush_idle_agent_inbox().await {
                let _ = accept.send(Err(message.clone()));
                let _ = respond_to.send(TurnOutcome::Error { message });
                return;
            }
            self.flush_pending_task_notices_before_user_turn().await;
            let registration = async {
                let previous_items = self.turn_ctx.chat.items().await?;
                let previous_ledger = self.turn_ctx.chat.usage_snapshot().await?;
                let index = self.turn_ctx.chat.reserve_prompt_index().await?;
                let TurnRequest::Prompt { text, image_spans } = &request else {
                    unreachable!()
                };
                self.turn_ctx
                    .chat
                    .push_item(protocol::ConversationItem::User(protocol::UserItem {
                        content: text.clone(),
                        images: super::commands::image_refs_in_span_order(image_spans),
                        prompt_index: Some(index),
                        skill_invocation: None,
                        created_at: None,
                        interjection: false,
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
        if !self
            .deliver_subagent_accept(accept, accepted_id.clone(), hold)
            .await
        {
            let outcome = if let Some((index, items, ledger)) = registered {
                match self
                    .turn_ctx
                    .chat
                    .discard_unaccepted_prompt(index, items, ledger)
                    .await
                {
                    Ok(()) => TurnOutcome::Cancelled,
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
        *self
            .hub
            .last_accepted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(accepted_id);
        if self.running.is_some() || !start_if_idle {
            let _ = self.enqueue_prompt(prompt_id, request, respond_to, inject_target);
            return;
        }
        let persisted_prompt_index = registered.map(|(index, _, _)| index);
        if self.start_turn_input(
            prompt_id,
            TurnStart {
                request,
                persisted_prompt_index,
            },
            respond_to,
        ) {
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
        let definition = self.agent.definition.clone();
        let policy = self.turn_ctx.effective_policy();
        let skills = self.turn_ctx.extensions.skills_config();
        let discovery_roots = self.turn_ctx.extensions.discovery_roots();
        let max_turns = 100;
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
        reload_spec.definition = PersistedAgentDefinition::from_definition(&definition);
        reload_spec.policy = PersistedSessionPolicy::from_policy(&policy);
        reload_spec.skills = skills.clone();
        reload_spec.discovery_roots = discovery_roots.clone();
        reload_spec.auto_compact_threshold_percent = auto_compact_threshold_percent;
        reload_spec.max_turns = max_turns;
        reload_spec.route = PersistedRouteSettings::from_route(&route, thinking);
        Ok(ChildSessionConfig {
            cwd: self.turn_ctx.cwd.clone(),
            definition,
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
            definition: PersistedAgentDefinition::from_definition(&self.agent.definition),
            policy: PersistedSessionPolicy::from_policy(&effective_policy),
            skills: self.turn_ctx.extensions.skills_config(),
            discovery_roots: self.turn_ctx.extensions.discovery_roots(),
            auto_compact_threshold_percent: self.turn_ctx.sampler.auto_compact_threshold_percent(),
            max_turns: self.turn_ctx.max_turns.unwrap_or(100),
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
            can_delegate: role.can_delegate && effective_tool_scope.allows("spawn_agent"),
            can_background_bash,
            fork_turns: tools::ForkTurns::None,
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
        let endpoint = in_effect_endpoint(&self.turn_ctx.sampler, self.turn_ctx.accepts_images);
        RouteSnapshot {
            route_name: self.turn_ctx.route_name.clone(),
            model_id: endpoint.model.clone(),
            parallel_tool_calls: endpoint.parallel_tool_calls,
            endpoint,
            reasoning: self.turn_ctx.reasoning,
            startup_thinking: self.stored_thinking(),
            thinking_map: self.turn_ctx.thinking_map.clone(),
        }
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

    fn bind_catalog_provider_origin(&mut self) {
        self.bind_provider_origin(
            self.catalog_provider_origins
                .get(&self.turn_ctx.route_name)
                .cloned(),
        );
    }

    fn replace_route_catalog(
        &mut self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: protocol::ThinkingLevel,
        origins: Option<RouteCatalogOrigins>,
    ) {
        self.turn_ctx.routes = routes;
        self.turn_ctx.default_thinking_level = default_thinking_level;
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
    }

    fn discard_unprocessed(&mut self) {
        while let Ok(cmd) = self.mailbox.try_recv() {
            self.nack_unprocessed(cmd);
        }
        while let Some(cmd) = self.deferred.pop_front() {
            self.nack_unprocessed(cmd);
        }
    }

    fn nack_unprocessed(&mut self, cmd: SessionCommand) {
        match cmd {
            SessionCommand::SubmitSubagentPrompt {
                accept, respond_to, ..
            } => {
                let _ = accept.send(Err("session shut down".into()));
                let _ = respond_to.send(TurnOutcome::Cancelled);
            }
            SessionCommand::Prompt { respond_to, .. }
            | SessionCommand::SkillPrompt { respond_to, .. } => {
                let _ = respond_to.send(TurnOutcome::Cancelled);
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
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::Rewind { respond_to, .. } => {
                let _ = respond_to.send(RewindReport::error("session shut down"));
            }
            SessionCommand::SetRoute { respond_to, .. }
            | SessionCommand::SetModel { respond_to, .. }
            | SessionCommand::SetEffort { respond_to, .. }
            | SessionCommand::SetSkillEnabled { respond_to, .. }
            | SessionCommand::Reconnect { respond_to, .. }
            | SessionCommand::Reload { respond_to, .. }
            | SessionCommand::SkillsReload { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::ReplaceRoutes { respond_to, .. } => {
                let _ = respond_to.send(());
            }
            SessionCommand::ReadAutoCompactThreshold { respond_to } => {
                let _ = respond_to.send(self.turn_ctx.sampler.auto_compact_threshold_percent());
            }
            SessionCommand::QueueTake { respond_to, .. } => {
                let _ = respond_to.send(None);
            }
            SessionCommand::Cancel { respond_to, .. } => {
                let _ = respond_to.send(Vec::new());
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
            SessionCommand::BackgroundActiveBash { respond_to } => {
                let _ = respond_to.send(Err(tools::TransferError::Other("session shut down".into())));
            }
            SessionCommand::DrainAgentInbox { accept, .. } => {
                let _ = accept.send(Err("session shut down".into()));
            }
            SessionCommand::SnapshotForFork { respond_to } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            _ => {}
        }
    }

    async fn shutdown_session(&mut self) -> bool {
        if self.shutdown_finished {
            return true;
        }
        self.turn_ctx.bridge.tasks.close_admissions();
        let hold_epoch = self.shutdown_hold_epoch.load(Ordering::SeqCst);
        let hold = self
            .shutdown_test_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut failure = match (&self.fired_hold_epoch, hold) {
            (Some((prev_epoch, prev_err)), _) if *prev_epoch == hold_epoch => prev_err.clone(),
            (_, Some(hold)) => {
                hold.started.notify_one();
                hold.release.notified().await;
                let err = hold.fail_with;
                self.fired_hold_epoch = Some((hold_epoch, err.clone()));
                err
            }
            (_, None) => {
                self.fired_hold_epoch = Some((hold_epoch, None));
                None
            }
        };
        if !self.local_teardown_done {
            self.fail_queue(TurnOutcome::Cancelled);
            self.publish_queue_state();
            self.cancel_skills_reload();
            if let Some(op) = self.skills_reload.take() {
                let _ = op.respond_to.send(Err("cancelled".into()));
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
        let result: Result<tools::ShutdownCleanupReport, String> = match failure {
            Some(message) => Err(message),
            None => Ok(shutdown_report),
        };
        if clean {
            self.shutdown_finished = true;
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
        self.turn_ctx
            .extensions
            .apply_mcp_tools(&self.turn_ctx.bridge);
        self.turn_ctx
            .extensions
            .commit_completion(status, next_generation);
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

    fn route_switch_busy(&self) -> bool {
        self.running.is_some() || !self.queued.is_empty() || self.skills_reload.is_some()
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

    async fn apply_set_route(
        &mut self,
        route_name: String,
        model_id: String,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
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
        if same && !self.turn_ctx.sampling_blocked {
            if self.turn_ctx.sampler.current_endpoint() == snapshot.endpoint {
                self.bind_catalog_provider_origin();
                let _ = respond_to.send(Ok(()));
                return;
            }
            // The route row only stores provider, model, and thinking. An
            // address change still has to move the sampler and the request scope.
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
            let thinking = clamp_retained_thinking(
                snapshot.reasoning,
                &snapshot.thinking_map,
                self.stored_thinking(),
            );
            if self
                .turn_ctx
                .sampler
                .update_endpoint(snapshot.endpoint.clone())
                .is_err()
            {
                let _ = respond_to.send(Err("model switch failed".into()));
                return;
            }
            self.store_thinking(thinking);
            publish_live(&self.turn_ctx.live_route, &snapshot, thinking);
            self.turn_ctx.thinking_map = snapshot.thinking_map;
            self.turn_ctx.reasoning = snapshot.reasoning;
            self.turn_ctx.accepts_images = snapshot.endpoint.accepts_images;
            self.turn_ctx.provider_scope = scope;
            self.bind_catalog_provider_origin();
            self.turn_ctx.compact.clear_sticky();
            self.note_runtime_windows();
            let _ = respond_to.send(Ok(()));
            return;
        }
        // A blocked session must append again so the last route row matches the
        // sampler. The same model keeps the level already chosen with /effort.
        let thinking = if same {
            self.stored_thinking()
        } else {
            thinking_for_snapshot(&snapshot, self.turn_ctx.default_thinking_level)
        };
        let previous = protocol::RouteItem {
            provider: self.turn_ctx.route_name.clone(),
            model: self.turn_ctx.provider_scope.model.clone(),
            thinking: self.stored_thinking(),
        };
        let saved = protocol::RouteItem {
            provider: snapshot.route_name.clone(),
            model: snapshot.model_id.clone(),
            thinking,
        };
        if self.turn_ctx.chat.append_route(saved).await.is_err() {
            let _ = respond_to.send(Err("route save failed".into()));
            return;
        }
        let scope = match sampler::derive_provider_scope(
            snapshot.endpoint.api_backend,
            None,
            snapshot.model_id.clone(),
            &snapshot.endpoint.base_url,
        ) {
            Ok(scope) => scope,
            Err(_) => {
                self.finish_failed_switch(previous, respond_to).await;
                return;
            }
        };
        let accepts_images = snapshot.endpoint.accepts_images;
        if self
            .turn_ctx
            .sampler
            .update_endpoint(snapshot.endpoint.clone())
            .is_err()
        {
            self.finish_failed_switch(previous, respond_to).await;
            return;
        }
        publish_live(&self.turn_ctx.live_route, &snapshot, thinking);
        self.turn_ctx.thinking_map = snapshot.thinking_map;
        self.turn_ctx.reasoning = snapshot.reasoning;
        self.turn_ctx.accepts_images = accepts_images;
        self.store_thinking(thinking);
        self.turn_ctx.route_name = snapshot.route_name;
        self.turn_ctx.provider_scope = scope;
        self.turn_ctx.sampling_blocked = false;
        self.bind_catalog_provider_origin();
        self.turn_ctx.compact.clear_sticky();
        self.note_runtime_windows();
        let _ = respond_to.send(Ok(()));
    }

    fn note_runtime_windows(&mut self) {
        let context_window = self.turn_ctx.sampler.context_window();
        let max_completion_tokens = self.turn_ctx.sampler.max_completion_tokens();
        let sampler_model = self.turn_ctx.sampler.model();
        let Some(slot) = self.turn_ctx.live_route.clone() else {
            return;
        };
        let changed = {
            let mut live = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if live.endpoint.model != sampler_model || live.model_id != sampler_model {
                return;
            }
            if live.endpoint.context_window == context_window
                && live.endpoint.max_completion_tokens == max_completion_tokens
            {
                false
            } else {
                live.endpoint.context_window = context_window;
                live.endpoint.max_completion_tokens = max_completion_tokens;
                true
            }
        };
        if changed {
            self.publish_live_config();
            let _ = self.turn_ctx.events.send(SessionEvent::ModelWindows {
                context_window,
                max_completion_tokens,
            });
        }
    }

    async fn finish_failed_switch(
        &mut self,
        previous: protocol::RouteItem,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if self.turn_ctx.chat.append_route(previous).await.is_err() {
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
        if !self.turn_ctx.reasoning {
            let _ = respond_to.send(Err("does not support reasoning".into()));
            return;
        }
        if self.stored_thinking() == Some(level) {
            let _ = respond_to.send(Ok(()));
            return;
        }
        if !self.turn_ctx.thinking_map.contains_key(&level) {
            let _ = respond_to.send(Err("unknown effort".into()));
            return;
        }
        let saved = protocol::RouteItem {
            provider: self.turn_ctx.route_name.clone(),
            model: self.turn_ctx.provider_scope.model.clone(),
            thinking: Some(level),
        };
        if self.turn_ctx.chat.append_route(saved).await.is_err() {
            let _ = respond_to.send(Err("route save failed".into()));
            return;
        }
        self.store_thinking(Some(level));
        // The new last row names this sampler's provider and model, so the
        // disk route and the sampler are aligned again.
        self.turn_ctx.sampling_blocked = false;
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
        if self.running.is_some() || self.extension_op.is_some() || self.skills_reload.is_some() {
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
        if self.running.is_some() || self.extension_op.is_some() || self.skills_reload.is_some() {
            let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
            return;
        }
        let operation_id = uuid::Uuid::now_v7().to_string();
        let epoch = self.epoch;
        let cancel = CancellationToken::new();
        let ops = self.turn_ctx.extensions.clone();
        let cmd_tx = self.cmd_tx.clone();
        let worker_id = operation_id.clone();
        // Completion is delivered through the mailbox. Dropping the handle detaches
        // the worker; epoch and cancellation checks reject stale reload results.
        drop(tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || ops.reload_skills())
                .await
                .unwrap_or_else(|err| Err(format!("skills reload failed: {err}")));
            let _ = cmd_tx.send(SessionCommand::SkillsReloadCompleted {
                operation_id: worker_id,
                epoch,
                result,
            });
        }));
        self.skills_reload = Some(InFlightSkillsReload {
            operation_id,
            epoch,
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

    fn finish_skills_reload(
        &mut self,
        op: InFlightSkillsReload,
        result: Result<Arc<SkillCatalog>, String>,
    ) {
        if op.epoch != self.epoch || op.cancel.is_cancelled() {
            let _ = op.respond_to.send(Err("cancelled".into()));
            return;
        }
        match result {
            Ok(catalog) => {
                self.turn_ctx.extensions.replace_skills(catalog);
                self.turn_ctx
                    .extensions
                    .publish_skills(&self.turn_ctx.bridge);
                let _ = op.respond_to.send(Ok(()));
            }
            Err(error) => {
                let _ = op.respond_to.send(Err(error));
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

    fn apply_route_bind(&mut self, bind: RouteBind, origin: Option<ProviderOrigin>) {
        self.turn_ctx.route_name = bind.state.route_name;
        self.turn_ctx.provider_scope = bind.state.provider_scope;
        self.turn_ctx.accepts_images = bind.state.accepts_images;
        self.turn_ctx.reasoning = bind.state.reasoning;
        self.turn_ctx.thinking_map = bind.state.thinking_map;
        self.store_thinking(bind.state.thinking);
        self.turn_ctx.sampling_blocked = bind.sampling_blocked;
        if !bind.sampling_blocked {
            self.bind_provider_origin(origin);
            self.publish_bound_live();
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
        self.publish_live_config();
    }

    async fn poll_rewind(&mut self, target: Option<u64>) -> (bool, RewindReport) {
        let ctx = self.turn_ctx.clone();
        let current = self.current_route_memory();
        let provider_origins = self.catalog_provider_origins.clone();
        let startup_origin = self.startup_provider_origin.clone();
        let work = async move {
            await_rewind_test_hold(&ctx).await;
            let report = run_rewind(&ctx, target).await;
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
            (report, bind, origin)
        };
        tokio::pin!(work);
        let mut cancel_acks = Vec::new();
        let mut quiet_cancel_batch: Option<Vec<RestoredQueueItem>> = None;
        let mut shutting_down = false;
        let mut mailbox_closed = false;
        let mut delete_reply = None;
        let mut pending_efforts = Vec::new();

        let (report, bind, origin) = loop {
            tokio::select! {
                finished = &mut work => break finished,
                task_event = self.task_event_rx.recv() => {
                    if let Some(event) = task_event {
                        self.handle_task_event_sync(event);
                    }
                }
                cmd = self.mailbox.recv(), if !shutting_down => match cmd {
                    None => {
                        mailbox_closed = true;
                        shutting_down = true;
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::Shutdown) => {
                        shutting_down = true;
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::ConfirmShutdown { respond_to }) => {
                        shutting_down = true;
                        self.note_shutdown_reply(respond_to);
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::ConfirmShutdownWithReport { respond_to }) => {
                        shutting_down = true;
                        self.note_shutdown_with_report_reply(respond_to);
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                        self.answer_snapshot(respond_to);
                    }
                    Some(SessionCommand::SnapshotForFork { respond_to }) => {
                        self.answer_fork_snapshot(respond_to).await;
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
                            shutting_down,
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
                            TurnRequest::Prompt { text, image_spans },
                            route,
                            accept,
                            respond_to,
                            false,
                        )
                        .await;
                    }
                    Some(SessionCommand::Cancel {
                        drop_queue,
                        quiet_drop,
                        respond_to,
                    }) => {
                        if drop_queue {
                            if quiet_drop {
                                quiet_cancel_batch = Some(self.quiet_drop_queue());
                            } else {
                                self.fail_queue(TurnOutcome::Cancelled);
                                quiet_cancel_batch = None;
                            }
                            self.publish_queue_state();
                        }
                        self.cancel_extension_op();
                        cancel_acks.push(respond_to);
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
                        self.queue_edit(prompt_id, text, image_spans, drain).await;
                    }
                    Some(SessionCommand::QueueSendNow { prompt_id }) => {
                        self.queue_send_now(prompt_id, false).await;
                    }
                    Some(SessionCommand::QueueSteer { prompt_id, expected_target }) => {
                        self.queue_steer(prompt_id, expected_target);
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
                            shutting_down = true;
                        }
                    }
                    Some(SessionCommand::Prompt {
                        prompt_id,
                        text,
                        image_spans,
                        route,
                        respond_to,
                    }) => {
                        self.handle_prompt(prompt_id, text, image_spans, route, respond_to, false).await;
                    }
                    Some(SessionCommand::SkillPrompt {
                        prompt_id,
                        name,
                        args,
                        original_input,
                        image_spans,
                        respond_to,
                    }) => {
                        self.enqueue_prompt(
                            prompt_id,
                            TurnRequest::Skill {
                                name,
                                args,
                                original_input,
                                image_spans,
                            },
                            respond_to,
                            None,
                        );
                    }
                    Some(SessionCommand::Compact { respond_to, .. }) => {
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
                        shutting_down = true;
                        delete_reply = Some(respond_to);
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                    }
                    Some(SessionCommand::Reconnect { respond_to, .. })
                    | Some(SessionCommand::Reload { respond_to, .. })
                    | Some(SessionCommand::SkillsReload { respond_to, .. })
                    | Some(SessionCommand::SetSkillEnabled { respond_to, .. })
                    | Some(SessionCommand::SetModel { respond_to, .. })
                    | Some(SessionCommand::SetRoute { respond_to, .. }) => {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                    }
                    Some(SessionCommand::SetEffort { level, respond_to }) => {
                        // Append is rejected while rewind holds the file. Apply after bind.
                        pending_efforts.push((level, respond_to));
                    }
                    Some(SessionCommand::ReplaceRoutes {
                        routes,
                        default_thinking_level,
                        origins,
                        respond_to,
                    }) => {
                        self.replace_route_catalog(routes, default_thinking_level, origins);
                        let _ = respond_to.send(());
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
                    Some(SessionCommand::SkillsReloadCompleted { .. }) => {}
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
                    Some(SessionCommand::BackgroundActiveBash { respond_to }) => {
                        let _ = respond_to.send(Err(tools::TransferError::NoActiveSpawnedBash));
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
                },
            }
        };
        if !shutting_down {
            if let Some(bind) = bind {
                self.apply_route_bind(bind, origin);
            }
            for (level, respond_to) in pending_efforts {
                self.apply_set_effort(level, respond_to).await;
            }
        } else {
            for (_, respond_to) in pending_efforts {
                let _ = respond_to.send(Err("session shut down".into()));
            }
        }

        let batch = quiet_cancel_batch.unwrap_or_default();
        for ack in cancel_acks {
            let _ = ack.send(batch.clone());
        }
        if shutting_down {
            if let Some(reply) = delete_reply {
                self.delete_reply = Some(reply);
            }
            let clean = self.shutdown_session().await;
            return (clean || mailbox_closed, report);
        }
        self.drain_task_events();
        let _ = self.flush_idle_agent_inbox().await;
        self.maybe_start_next().await;
        self.publish_queue_state();
        (false, report)
    }

    async fn run_manual_compact(
        &mut self,
        focus: Option<String>,
        respond_to: oneshot::Sender<Result<bool, String>>,
    ) -> bool {
        let cancel = CancellationToken::new();
        let ctx = self.turn_ctx.clone();
        let snapshot = ctx.extensions.turn_snapshot(&ctx.bridge);
        let images_omitted_emitted = AtomicBool::new(false);
        let work = compact_chat(
            &ctx,
            &cancel,
            focus.as_deref(),
            &snapshot.tools,
            &snapshot.extension_context,
            &images_omitted_emitted,
        );
        tokio::pin!(work);
        let mut cancel_acks = Vec::new();
        let mut quiet_cancel_batch: Option<Vec<RestoredQueueItem>> = None;
        let mut shutting_down = false;
        let mut mailbox_closed = false;
        let mut delete_reply = None;

        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                task_event = self.task_event_rx.recv() => {
                    if let Some(event) = task_event {
                        self.handle_task_event_sync(event);
                    }
                }
                cmd = self.mailbox.recv(), if !shutting_down => match cmd {
                    None => {
                        mailbox_closed = true;
                        shutting_down = true;
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                    }
                    Some(SessionCommand::Shutdown) => {
                        shutting_down = true;
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                    }
                    Some(SessionCommand::ConfirmShutdown { respond_to }) => {
                        shutting_down = true;
                        self.note_shutdown_reply(respond_to);
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                    }
                    Some(SessionCommand::ConfirmShutdownWithReport { respond_to }) => {
                        shutting_down = true;
                        self.note_shutdown_with_report_reply(respond_to);
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                    }
                    Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                        self.answer_snapshot(respond_to);
                    }
                    Some(SessionCommand::SnapshotForFork { respond_to }) => {
                        self.answer_fork_snapshot(respond_to).await;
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
                            shutting_down,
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
                            TurnRequest::Prompt { text, image_spans },
                            route,
                            accept,
                            respond_to,
                            false,
                        )
                        .await;
                    }
                    Some(SessionCommand::Cancel {
                        drop_queue,
                        quiet_drop,
                        respond_to,
                    }) => {
                        if drop_queue {
                            if quiet_drop {
                                quiet_cancel_batch = Some(self.quiet_drop_queue());
                            } else {
                                self.fail_queue(TurnOutcome::Cancelled);
                                quiet_cancel_batch = None;
                            }
                            self.publish_queue_state();
                        }
                        self.cancel_extension_op();
                        cancel.cancel();
                        cancel_acks.push(respond_to);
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
                        self.queue_edit(prompt_id, text, image_spans, drain).await;
                    }
                    Some(SessionCommand::QueueSendNow { prompt_id }) => {
                        self.queue_send_now(prompt_id, false).await;
                    }
                    Some(SessionCommand::QueueSteer { prompt_id, expected_target }) => {
                        self.queue_steer(prompt_id, expected_target);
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
                            shutting_down = true;
                            cancel.cancel();
                        }
                    }
                    Some(SessionCommand::Prompt {
                        prompt_id,
                        text,
                        image_spans,
                        route,
                        respond_to,
                    }) => {
                        self.handle_prompt(prompt_id, text, image_spans, route, respond_to, false).await;
                    }
                    Some(SessionCommand::SkillPrompt {
                        prompt_id,
                        name,
                        args,
                        original_input,
                        image_spans,
                        respond_to,
                    }) => {
                        self.enqueue_prompt(
                            prompt_id,
                            TurnRequest::Skill {
                                name,
                                args,
                                original_input,
                                image_spans,
                            },
                            respond_to,
                            None,
                        );
                    }
                    Some(SessionCommand::Compact { focus: _, respond_to }) => {
                        let _ = respond_to.send(Err("compact is already running".into()));
                    }
                    Some(SessionCommand::Rewind { respond_to, .. }) => {
                        let _ = respond_to.send(RewindReport::error("compact is already running"));
                    }
                    Some(SessionCommand::GetItems { respond_to }) => {
                        let result = self.turn_ctx.chat.items().await.map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
                    }
                    Some(SessionCommand::Delete { respond_to }) => {
                        shutting_down = true;
                        delete_reply = Some(respond_to);
                        self.fail_queue(TurnOutcome::Cancelled);
                        self.publish_queue_state();
                        cancel.cancel();
                    }
                    Some(SessionCommand::Reconnect { respond_to, .. })
                    | Some(SessionCommand::Reload { respond_to, .. })
                    | Some(SessionCommand::SkillsReload { respond_to, .. })
                    | Some(SessionCommand::SetSkillEnabled { respond_to, .. })
                    | Some(SessionCommand::SetModel { respond_to, .. })
                    | Some(SessionCommand::SetRoute { respond_to, .. }) => {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                    }
                    Some(SessionCommand::SetEffort { level, respond_to }) => {
                        self.apply_set_effort(level, respond_to).await;
                    }
                    Some(SessionCommand::ReplaceRoutes {
                        routes,
                        default_thinking_level,
                        origins,
                        respond_to,
                    }) => {
                        self.replace_route_catalog(routes, default_thinking_level, origins);
                        let _ = respond_to.send(());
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
                    Some(SessionCommand::SkillsReloadCompleted { .. }) => {}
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
                    Some(SessionCommand::BackgroundActiveBash { respond_to }) => {
                        let _ = respond_to.send(Err(tools::TransferError::NoActiveSpawnedBash));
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
                },
            }
        };

        match &result {
            Ok(CompactOutcome::Compacted { request_tokens, .. }) => {
                self.turn_ctx.compact.clear_sticky();
                if *request_tokens > self.turn_ctx.sampler.context_window() {
                    self.turn_ctx.compact.suppress_sticky();
                }
            }
            Ok(CompactOutcome::Failed {
                kind: CompactFailKind::Size,
                ..
            }) => {
                self.turn_ctx.compact.suppress_sticky();
            }
            _ => {}
        }
        let command_result = match result {
            Ok(CompactOutcome::Compacted { .. }) => Ok(true),
            Ok(CompactOutcome::NothingToCompact) => Ok(false),
            Ok(CompactOutcome::Cancelled) => Err("compact cancelled".into()),
            Ok(CompactOutcome::Failed { message, .. }) => Err(message),
            Err(error) => Err(error.to_string()),
        };
        if !shutting_down {
            let _ = self.flush_idle_agent_inbox().await;
        }
        let _ = respond_to.send(command_result);
        let batch = quiet_cancel_batch.unwrap_or_default();
        for ack in cancel_acks {
            let _ = ack.send(batch.clone());
        }

        if shutting_down {
            if let Some(reply) = delete_reply {
                self.delete_reply = Some(reply);
            }
            let clean = self.shutdown_session().await;
            return clean || mailbox_closed;
        }
        self.maybe_start_next().await;
        self.publish_queue_state();
        false
    }

    pub(crate) async fn run(mut self) {
        let snapshots = self.turn_ctx.bridge.tasks.log_store()
            .map(|store| store.recovered_snapshots()).unwrap_or_default();
        if !snapshots.is_empty() {
            match self.turn_ctx.chat.rewind_history().await {
                Ok(items) => self.coordinator.lock().unwrap().restore_from_history(
                    &snapshots, &items, &self.turn_ctx.bridge.tasks,
                ),
                Err(error) => { let _ = self.turn_ctx.events.send(SessionEvent::Error {
                    message: format!("failed to restore background task history: {error}"),
                }); }
            }
        }
        // Resume restores the ledger from sidecar; header/status only paint after Usage.
        self.turn_ctx.emit_usage().await;
        let mut windows = self.turn_ctx.sampler.model_windows();
        windows.borrow_and_update();
        self.note_runtime_windows();
        let mut windows_open = true;
        let mut stop = false;
        loop {
            let cmd = if let Some(cmd) = self.deferred.pop_front() {
                Some(cmd)
            } else if stop {
                break;
            } else {
                tokio::select! {
                    cmd = self.mailbox.recv() => cmd,
                    fin = self.finished_rx.recv() => {
                        let Some(TurnFinished { prompt_id, outcome }) = fin else {
                            if self.begin_shutdown_or_delete(None).await {
                                stop = true;
                            }
                            continue;
                        };
                        if self.handle_turn_finished(prompt_id, outcome).await {
                            stop = true;
                        }
                        continue;
                    }
                    task_event = self.task_event_rx.recv() => {
                        if let Some(event) = task_event {
                            self.handle_task_event(event).await;
                        }
                        continue;
                    }
                    changed = windows.changed(), if windows_open => {
                        match changed {
                            Ok(()) => self.note_runtime_windows(),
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
                Some(SessionCommand::Prompt {
                    prompt_id,
                    text,
                    image_spans,
                    route,
                    respond_to,
                }) => {
                    self.handle_prompt(prompt_id, text, image_spans, route, respond_to, true).await;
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
                    self.coordinator.lock().unwrap().set_auto_wake_suppressed(false);
                    let request = TurnRequest::Skill {
                        name,
                        args,
                        original_input,
                        image_spans,
                    };
                    if self.running.is_some() {
                        self.enqueue_prompt(prompt_id, request, respond_to, None);
                        continue;
                    }
                    if self.start_turn(prompt_id, request, respond_to).await {
                        self.publish_queue_state();
                    }
                }
                Some(SessionCommand::Compact { focus, respond_to }) => {
                    if self.extension_op.is_some() || self.skills_reload.is_some() {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                        continue;
                    }
                    if self.running.is_some() || !self.queued.is_empty() {
                        let _ = respond_to
                            .send(Err("a turn or queued prompt is already pending".into()));
                        continue;
                    }
                    if self.run_manual_compact(focus, respond_to).await {
                        stop = true;
                    }
                }
                Some(SessionCommand::Rewind { target, respond_to }) => {
                    if self.extension_op.is_some() || self.skills_reload.is_some() {
                        let _ = respond_to.send(RewindReport::error(EXTENSION_BUSY));
                        continue;
                    }
                    if self.running.is_some() || !self.queued.is_empty() {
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
                Some(SessionCommand::Cancel {
                    drop_queue,
                    quiet_drop,
                    respond_to,
                }) => {
                    self.handle_cancel(drop_queue, quiet_drop, respond_to);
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
                    self.queue_edit(prompt_id, text, image_spans, drain).await;
                }
                Some(SessionCommand::QueueSendNow { prompt_id }) => {
                    self.queue_send_now(prompt_id, true).await;
                }
                Some(SessionCommand::QueueSteer {
                    prompt_id,
                    expected_target,
                }) => {
                    self.queue_steer(prompt_id, expected_target);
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
                Some(SessionCommand::SetSkillEnabled {
                    name,
                    enabled,
                    respond_to,
                }) => {
                    if self.running.is_some() || self.skills_reload.is_some() {
                        let _ = respond_to.send(Err(EXTENSION_BUSY.into()));
                        continue;
                    }
                    self.turn_ctx.extensions.set_skill_enabled(&name, enabled);
                    self.turn_ctx
                        .extensions
                        .publish_skills(&self.turn_ctx.bridge);
                    let _ = respond_to.send(Ok(()));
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
                    self.apply_set_route(route_name, model_id, respond_to).await;
                }
                Some(SessionCommand::SetEffort { level, respond_to }) => {
                    self.apply_set_effort(level, respond_to).await;
                }
                Some(SessionCommand::ReplaceRoutes {
                    routes,
                    default_thinking_level,
                    origins,
                    respond_to,
                }) => {
                    self.replace_route_catalog(routes, default_thinking_level, origins);
                    let _ = respond_to.send(());
                }
                Some(SessionCommand::SetAutoCompactThreshold { percent }) => {
                    self.turn_ctx
                        .sampler
                        .set_auto_compact_threshold_percent(percent);
                }
                Some(SessionCommand::ReadAutoCompactThreshold { respond_to }) => {
                    let _ = respond_to.send(self.turn_ctx.sampler.auto_compact_threshold_percent());
                }
                Some(SessionCommand::SkillsReloadCompleted {
                    operation_id,
                    epoch,
                    result,
                }) => {
                    self.apply_skills_reload_completed(operation_id, epoch, result);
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
                Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                    self.answer_snapshot(respond_to);
                }
                Some(SessionCommand::SnapshotForFork { respond_to }) => {
                    self.answer_fork_snapshot(respond_to).await;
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
                        false,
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
                        TurnRequest::Prompt { text, image_spans },
                        route,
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
                Some(SessionCommand::BackgroundActiveBash { respond_to }) => {
                    let effective = self.turn_ctx.effective_policy();
                    let (_, denied) = super::tool_calls::evaluate_effective_policy(
                        &effective,
                        "bash",
                        &[tools::ToolAccess::Bash(String::new())],
                        &self.turn_ctx.cwd,
                    );
                    if let Some(reason) = denied {
                        let _ = respond_to.send(Err(tools::TransferError::Other(reason)));
                        continue;
                    }
                    let bash = self.turn_ctx.bridge.bash.clone();
                    tokio::spawn(async move {
                        let result = bash.transfer().await;
                        let _ = respond_to.send(result);
                    });
                }
                Some(SessionCommand::Shutdown) => {
                    if self.begin_shutdown_or_delete(None).await {
                        stop = true;
                    }
                }
            }
        }
    }
}

async fn await_rewind_test_hold(ctx: &super::TurnCtx) {
    let hold = ctx
        .rewind_test_hold
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(hold) = hold {
        hold.started.notify_one();
        hold.release.notified().await;
    }
}

fn is_user_queued_request(request: &TurnRequest) -> bool {
    matches!(request, TurnRequest::Prompt { .. } | TurnRequest::Skill { .. })
}

fn is_user_queued(prompt: &QueuedPrompt) -> bool {
    is_user_queued_request(&prompt.request)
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
        TurnRequest::Prompt { text, image_spans } => {
            protocol::validate_image_spans(text, image_spans).is_ok()
        }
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
    let trimmed = input.trim_start();
    let Some(without_slash) = trimmed.strip_prefix('/') else {
        return input.to_string();
    };
    let (command, rest) = without_slash
        .split_once(char::is_whitespace)
        .unwrap_or((without_slash, ""));
    let (invoked_name, args) = if command == "skills" {
        let rest = rest.trim_start();
        rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
    } else {
        (command, rest)
    };
    if skills::normalize_skill_name(invoked_name) == skills::normalize_skill_name(name) {
        args.trim_start().to_string()
    } else {
        input.to_string()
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

fn first_line_truncated(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    line.chars().take(max_chars).collect()
}

/// Reserve and append at most one pending background-task notice batch to `chat`
/// before sampling the next non-background-wake turn (`Prompt`, `Skill`, or `AgentWake`).
pub(crate) async fn flush_pending_task_notices(
    coordinator: &Mutex<super::tasks::SessionTaskCoordinator>,
    chat: &chat::ChatStateHandle,
    tasks: &tools::TaskRegistry,
    events: &super::SessionEventSender,
) {
    if !coordinator.lock().unwrap().has_pending_delivery() {
        return;
    }
    let reservation = coordinator.lock().unwrap().reserve_next_batch(
        super::tasks::DEFAULT_MAX_NOTICE_ENTRIES,
        super::tasks::DEFAULT_MAX_NOTICE_BYTES,
    );
    let Some((draft, task_ids)) = reservation else {
        return;
    };
    let delivery_id = draft.delivery_id.clone();
    match chat.append_background_task_notice(draft).await {
        Ok(receipt) => {
            let anchor = coordinator.lock().unwrap().last_committed_prompt_index();
            coordinator.lock().unwrap().commit_batch_delivered(
                &task_ids,
                &delivery_id,
                receipt.notice_seq,
                anchor,
                tasks,
            );
        }
        Err(err) => {
            coordinator
                .lock()
                .unwrap()
                .rollback_reservation(&task_ids, &delivery_id);
            let _ = events.send(SessionEvent::Error {
                message: format!("failed to append background task notice: {err}"),
            });
        }
    }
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
            let outcome = TurnOutcome::Error {
                message: "session actor exited mid-turn".into(),
            };
            let _ = self.turn_ctx.events.send(SessionEvent::TurnEnded {
                prompt_id: turn_id.clone(),
                outcome: outcome.clone(),
            });
            self.emit_turn_ended_hook(&turn_id, &outcome);
            if let Some(drainer) = &self.turn_ctx.inbox_drainer {
                let _ = drainer.on_turn_finished_and_claim_next(&turn_id, &outcome, false);
            }
        }
        let remaining: Vec<_> = self.queued.drain(..).collect();
        for queued in remaining {
            if matches!(queued.request, TurnRequest::AgentWake { .. }) {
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
                },
                respond_to: b_tx,
                inject_target: None,
                lease_id: None,
            },
            QueuedPrompt {
                prompt_id: "C".into(),
                request: TurnRequest::Skill {
                    name: "review".into(),
                    args: "src".into(),
                    original_input: "/skill review src".into(),
                    image_spans: Vec::new(),
                },
                respond_to: c_tx,
                inject_target: None,
                lease_id: None,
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
                "grok-4",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::new(super::super::RewindState::new(jsonl)),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            inject_pause: TurnCtx::idle_inject_pause(),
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
            rewind_test_hold: TurnCtx::idle_rewind_hold(),
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: true,
            changes: None,
            executor_session_id: "sess-1".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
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
        };
        let agent = agent::AgentBuilder::new(
            dir.path().to_path_buf(),
            agent::AgentDefinition::builtin(),
        )
        .tools(bridge)
        .build();
        let mut actor = SessionActor::new(
            agent,
            turn_ctx,
            mailbox,
            cmd_tx,
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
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
                needs_model_delivery: false,
                origin_branch_active: true,
            },
        });

        // Also start a second task whose TaskStarted arrives during wake-turn-7, then completes after turn ends.
        task_sink.emit_started(tools::TaskStartEvent {
            id: "bg-late-complete".into(),
            command: "sleep 2".into(),
            description: None,
            cwd: None,
            started_at_ms: 110,
            tool_call_id: Some("call-bg-10".into()),
            owner_session_id: None,
        });

        let _ = actor
            .handle_turn_finished(
                "wake-turn-7".into(),
                TurnOutcome::Completed {
                    final_text: "done".into(),
                },
            )
            .await;

        task_sink.emit_completed(tools::TaskCompleteEvent {
            id: "bg-late-complete".into(),
            snapshot: tools::TaskRecordSnapshot {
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
                    ..
                } => started_corrs.push((task_id, correlation)),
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
                "grok-4",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::new(super::super::RewindState::new(jsonl)),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            inject_pause: TurnCtx::idle_inject_pause(),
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
            rewind_test_hold: TurnCtx::idle_rewind_hold(),
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-drop".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: false,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: Some(drainer.clone()),
            current_turn_id: TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
        };
        let agent = agent::AgentBuilder::new(
            dir.path().to_path_buf(),
            agent::AgentDefinition::builtin(),
        )
        .tools(bridge)
        .build();
        let mut actor = SessionActor::new(
            agent,
            turn_ctx,
            mailbox,
            cmd_tx,
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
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
                "grok-4",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::new(super::super::RewindState::new(jsonl)),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            inject_pause: TurnCtx::idle_inject_pause(),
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
            rewind_test_hold: TurnCtx::idle_rewind_hold(),
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-teardown".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: true,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            current_turn_id: TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
        };
        let agent = agent::AgentBuilder::new(
            dir.path().to_path_buf(),
            agent::AgentDefinition::builtin(),
        )
        .tools(bridge)
        .build();
        let mut actor = SessionActor::new(
            agent,
            turn_ctx,
            mailbox,
            cmd_tx.clone(),
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            SubagentOrigins::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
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
            .send(SessionCommand::ConfirmShutdown { respond_to: shut_tx })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), shut_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(cmd_tx);
        let _ = task.await;
    }

    fn build_actor_for_test(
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
    ) {
        let rt = tokio::runtime::Handle::current();
        let chat = tokio::task::block_in_place(|| {
            rt.block_on(chat::ChatStateHandle::spawn(jsonl.clone(), "sys".into()))
        })
        .unwrap();
        let (sampler, probe) = sampler::scripted_handle(scripts);
        let (event_tx, _event_rx) = super::super::session_event_channel();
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
                "grok-4",
            ),
            policy: tools::SessionPolicy::default(),
            events: event_tx,
            max_turns: Some(100),
            rewind: Arc::clone(&rewind),
            compact: super::super::CompactPolicy::new(),
            extensions: super::super::ExtensionOps::disabled(),
            cmd_tx: cmd_tx.clone(),
            inject_pause: TurnCtx::idle_inject_pause(),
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
            rewind_test_hold,
            steer_note: super::super::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: "sess-test".into(),
            change_turn: TurnCtx::idle_change_turn(),
            background_task_auto_wake: true,
            tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            current_turn_id: TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
        };
        let agent = agent::AgentBuilder::new(cwd, agent::AgentDefinition::builtin())
            .tools(bridge)
            .build();
        let actor = SessionActor::new(
            agent,
            turn_ctx,
            mailbox,
            cmd_tx.clone(),
            finished_tx,
            finished_rx,
            BTreeMap::new(),
            None,
            origins,
            shutdown_test_hold,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            SessionHub::new(),
            task_event_rx,
        );
        (actor, cmd_tx, rewind, probe)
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
        initial_origins.providers.insert("p1".into(), p1_origin.clone());
        let (actor, cmd_tx, _, _) = build_actor_for_test(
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
                    providers: catalog_providers,
                    startup: None,
                    live: Arc::new(Mutex::new(None)),
                    bind_active: None,
                }),
                respond_to: rep_tx,
            })
            .unwrap();
        rep_rx.await.unwrap();

        let (snap_tx, snap_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::SnapshotForFork { respond_to: snap_tx })
            .unwrap();
        let snap = snap_rx.await.unwrap().unwrap();
        assert_eq!(snap.origins.providers.get("p1"), Some(&p1_origin));
        assert_eq!(snap.origins.providers.get("p2"), Some(&p2_origin));

        let (shut_tx, shut_rx) = oneshot::channel();
        cmd_tx
            .send(SessionCommand::ConfirmShutdown { respond_to: shut_tx })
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
        let (actor, cmd_tx, _, _) = build_actor_for_test(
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
            .send(SessionCommand::ConfirmShutdown { respond_to: shut_tx })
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
        let (mut actor, _cmd_tx, rewind, _probe) = build_actor_for_test(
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
            ) -> Option<super::super::NextAgentTurn> {
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("idle-flush.jsonl");
        let (mut actor, _cmd_tx, _rewind, _probe) = build_actor_for_test(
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
        actor.turn_ctx.inbox_drainer = Some(Arc::new(RecordingDrainer(actor.turn_ctx.chat.clone())));

        let (acc_tx, acc_rx) = oneshot::channel();
        let (res_tx, _res_rx) = oneshot::channel();
        actor
            .admit_subagent_prompt(
                "u-idle".into(),
                super::TurnRequest::Prompt {
                    text: "new user prompt".into(),
                    image_spans: Vec::new(),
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
            ) -> Option<super::super::NextAgentTurn> {
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("idle-flush-err.jsonl");
        let (mut actor, _cmd_tx, _rewind, _probe) = build_actor_for_test(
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
}
