use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use agent::Agent;
use mcp::McpServerConfig;
use protocol::{AuthScheme, ImageSpan, InvocationOutcome};
use skills::SkillCatalog;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::client_prompt::ClientSubmission;
use super::commands::{
    merge_pending_transition, FollowUpRoute, PendingTurnTransition, RestoredQueueItem, SteerLease,
    SteerPayload, SteerResolveReason, TurnKey,
};
use super::compact::{
    compact_chat, format_unconfirmed, CompactFailKind, CompactOutcome, SessionOperationGuard,
};
use super::events::{SessionSendError, StopCause};
use super::rewind_cmd::run_rewind;
use super::route_bind::{
    bind_recorded_route, clamp_retained_thinking, in_effect_endpoint, last_route,
    memory_from_parts, publish_effort_level, publish_in_effect, publish_live,
    thinking_for_snapshot, RouteBind, RouteMemoryState,
};
use super::steer::await_inject_pause;
use super::turn::{spawn_turn_supervisor, CoreTurnPhase, TurnFinished, TurnStart};
use super::{
    ExtensionOperationKind, ExtensionServerStatus, LiveRouteConfig, QueuedKind, QueuedPromptView,
    RewindReport, RouteCatalogOrigins, RouteConfigSnapshot, RouteOriginBinding, RouteSnapshot,
    RunningTurn, SessionCommand, SessionEvent, SessionHub, SessionOperation, SessionStopHook,
    ShutdownTestHold, SubagentAcceptSendHold, SubagentTaintTestHold, TurnCtx, TurnOutcome,
    TurnRequest,
};
use crate::subagents::{
    definition_fingerprint, ChildSessionConfig, ConfigRef, ConfigSourceRef, CredentialRef,
    PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy,
    ProviderOrigin, SubagentOrigins,
};

const EXTENSION_BUSY: &str = "busy";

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
    #[allow(dead_code)]
    join: JoinHandle<()>,
    respond_to: oneshot::Sender<Result<(), String>>,
    pending_result: Option<Result<Arc<SkillCatalog>, String>>,
}

pub(crate) struct SessionActor {
    #[allow(dead_code)]
    // Agent definition and tool configuration owned by this session.
    agent: Agent,
    // Shared context used to execute conversation turns.
    turn_ctx: TurnCtx,
    // The turn currently running, if any.
    running: Option<RunningTurn>,
    // Prompts submitted while a turn is already running.
    queued: VecDeque<QueuedPrompt>,
    queue_funding: Option<super::events::QueueFunding>,
    last_queue_state: Option<(SessionEvent, protocol::ContentReservation)>,
    config_queue: VecDeque<super::config_commit::PendingConfig>,
    config_revision: u64,
    committing_prompt: Option<String>,
    config_durability_error: Option<String>,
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
    active_leases: HashMap<u64, ActiveSteerLease>,
    delete_reply: Option<oneshot::Sender<Result<(), String>>>,
    exit_after_transition: bool,
    mcp_servers: BTreeMap<String, McpServerConfig>,
    reload_seed: Option<PersistedChildConfig>,
    origins: SubagentOrigins,
    catalog_provider_origins: BTreeMap<String, ProviderOrigin>,
    startup_provider_origin: Option<ProviderOrigin>,
    live_config: Option<LiveRouteConfig>,
    shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
    subagent_taint_hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
    accept_send_hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
    hub: SessionHub,
    shutdown_replies: Vec<oneshot::Sender<Result<(), String>>>,
    shutdown_finished: bool,
    client_insert_pending: bool,
    phase: CoreTurnPhase,
    holding_release: Option<String>,
    /// Prompt id of a local command that must finish writing before the next sampler starts.
    local_hold: Option<String>,
    /// When the held turn is released, start the queue only if the worker end asked to.
    release_starts_queue: bool,
    /// The explicit SendNow target transfers from the completed transition.
    /// Only that row may bypass an unrelated edit hold at the write barrier.
    release_selected: Option<String>,
    released_turns: HashSet<String>,
    /// Pauses automatic queue drain until the next real user prompt.
    waiting_user: bool,
    /// The initial committed window is announced once even when it matches the route.
    windows_announced: bool,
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
    ) -> Self {
        let waiting_user = waiting_user_pending(&turn_ctx.chat.path());
        let catalog_provider_origins = origins.providers.clone();
        let startup_provider_origin = turn_ctx
            .startup_route
            .as_ref()
            .and_then(|route| origins.providers.get(&route.route_name).cloned());
        let mut actor = Self {
            agent,
            turn_ctx,
            running: None,
            queued: VecDeque::new(),
            queue_funding: None,
            last_queue_state: None,
            config_queue: VecDeque::new(),
            config_revision: 0,
            committing_prompt: None,
            config_durability_error: None,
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
            catalog_provider_origins,
            startup_provider_origin,
            live_config: None,
            shutdown_test_hold,
            subagent_taint_hold,
            accept_send_hold,
            hub,
            shutdown_replies: Vec::new(),
            shutdown_finished: false,
            client_insert_pending: false,
            phase: CoreTurnPhase::Idle,
            holding_release: None,
            release_starts_queue: false,
            release_selected: None,
            released_turns: HashSet::new(),
            waiting_user,
            local_hold: None,
            windows_announced: false,
        };
        actor.prime_initialize();
        actor
    }

    /// Admission pays for the finite lifecycle already being accepted. A row
    /// can leave the queue once, then its worker closes admission and retires.
    /// A deferred local echo adds one replacement by its `-run` row. Each live
    /// lease has one resolution. Repeated external edits/leases prepare anew.
    fn prepare_queue_change(&self, extra: Option<(&str, &TurnRequest, bool, bool)>, new_lease: bool) -> Result<Option<super::events::PreparedQueueFunding>, ()> {
        if self.turn_ctx.events.is_closed() { return Err(()); }
        let Some(budget) = self.turn_ctx.events.queue_budget() else { return Ok(None); };
        let mut bytes = std::mem::size_of::<SessionEvent>();
        let mut longest_id = self.running.as_ref().map_or("", |r| r.prompt_id.as_str());
        let mut future = self.running.as_ref().map_or(0, |r| 1 + usize::from(r.admission_open));
        for row in &self.queued {
            bytes = bytes.saturating_add(queue_row_bytes(&row.prompt_id, &row.request));
            if row.prompt_id.len() > longest_id.len() { longest_id = &row.prompt_id; }
            future += 1 + usize::from(!row.local_only || row.release_to_turn) * 2 + usize::from(row.release_to_turn);
        }
        if let Some((id, request, local, deferred)) = extra {
            bytes = bytes.saturating_add(queue_row_bytes(id, request));
            if id.len() > longest_id.len() { longest_id = id; }
            future += 1 + usize::from(!local || deferred) * 2 + usize::from(deferred);
        }
        // A deferred echo's future id is exactly the current id plus "-run".
        let deferred_rows = self.queued.iter().filter(|r| r.release_to_turn).count() + usize::from(extra.is_some_and(|e| e.3));
        let suffix = usize::from(deferred_rows != 0) * "-run".len();
        let max_id_bytes = longest_id.len().saturating_add(suffix);
        bytes = bytes.saturating_add(max_id_bytes.saturating_mul(2)).saturating_add(deferred_rows * "-run".len());
        let sample_hold = budget.try_reserve(0, bytes.saturating_add(if deferred_rows == 0 { 0 } else { max_id_bytes })).map_err(|_| ())?;
        let mut queued = Vec::with_capacity(self.queued.len() + usize::from(extra.is_some()));
        for row in &self.queued {
            let mut view = queued_prompt_view(row);
            if row.release_to_turn { view.prompt_id = deferred_queue_id(&row.prompt_id); }
            queued.push(view);
        }
        if let Some((id, request, _, deferred)) = extra {
            let mut view = queue_request_view(id, request, false, false);
            if deferred { view.prompt_id = deferred_queue_id(id); }
            queued.push(view);
        }
        let mut id = String::with_capacity(max_id_bytes);
        id.push_str(longest_id);
        if suffix != 0 { id.push_str("-run"); }
        let sample = SessionEvent::PromptQueueState { running_prompt_id: Some(id.clone()), running_key: Some(TurnKey { prompt_id: id, generation: u64::MAX }), queued };
        // One immediate snapshot and a prospective row's PromptQueued notice,
        // plus exactly the remaining lifecycle edges.
        let slots = 1 + future + self.active_leases.len() + usize::from(new_lease) + usize::from(extra.is_some());
        let payload = super::events::event_payload_bytes(&sample);
        let SessionEvent::PromptQueueState { queued, .. } = &sample else { unreachable!() };
        let mirror_bytes = max_id_bytes.saturating_mul(2);
        let preview_bytes = std::mem::size_of::<super::QueuePreviews>() + 2 * std::mem::size_of::<usize>()
            + queued.iter().map(|row| std::mem::size_of::<String>() + row.preview.len()).sum::<usize>();
        let owners = payload.saturating_add(mirror_bytes).saturating_add(preview_bytes);
        let prepared = self.turn_ctx.events.prepare_queue_funding(self.queue_funding.as_ref(), &sample, slots, owners);
        drop((sample, sample_hold));
        prepared
    }

    fn commit_queue_change(&mut self, prepared: Option<super::events::PreparedQueueFunding>) {
        if let Some(prepared) = prepared { prepared.commit(&mut self.queue_funding); }
    }

    fn queue_unchanged(&self) -> bool {
        let Some((SessionEvent::PromptQueueState { running_prompt_id, running_key, queued }, _)) = &self.last_queue_state else { return false; };
        running_prompt_id.as_deref() == self.running.as_ref().map(|r| r.prompt_id.as_str())
            && running_key.as_ref() == self.running.as_ref().filter(|r| r.admission_open).map(|r| &r.key)
            && queued.len() == self.queued.len()
            && queued.iter().zip(&self.queued).all(|(view, row)| {
                let (text, images) = queue_request_parts(&row.request);
                view.prompt_id == row.prompt_id && view.text == text && view.image_spans == images
                    && view.inject == row.inject_target.is_some() && view.leased == row.lease_id.is_some()
                    && view.kind == if matches!(row.request, TurnRequest::Prompt { .. }) { QueuedKind::Prompt } else { QueuedKind::Skill }
            })
    }

    fn publish_queue_state(&mut self) {
        if self.turn_ctx.events.queue_budget().is_some() && self.queue_unchanged() {
            if self.running.is_none() && self.queued.is_empty() && self.active_leases.is_empty() { self.queue_funding = None; }
            return;
        }
        let bytes = std::mem::size_of::<SessionEvent>()
            + self.running.as_ref().map_or(0, |r| r.prompt_id.len() + if r.admission_open { r.key.prompt_id.len() } else { 0 })
            + self.queued.iter().map(|r| queue_row_bytes(&r.prompt_id, &r.request)).sum::<usize>();
        // Empty initial state has no accepted obligation yet. It still follows
        // ordinary admission; accepted lifecycle paths never replenish here.
        if self.queue_funding.is_none() && self.turn_ctx.events.queue_budget().is_some() {
            match self.prepare_queue_change(None, false) {
                Ok(prepared) => self.commit_queue_change(prepared),
                Err(()) => { self.fail_queue_budget(); return; }
            }
        }
        let mirror_bytes = self.running.as_ref().map_or(0, |r| r.prompt_id.len() + if r.admission_open { r.key.prompt_id.len() } else { 0 });
        let preview_bytes = std::mem::size_of::<super::QueuePreviews>() + 2 * std::mem::size_of::<usize>()
            + self.queued.iter().map(|r| std::mem::size_of::<String>() + preview_line(queue_request_parts(&r.request).0, 80).len()).sum::<usize>();
        let source_and_cache = self.queue_funding.as_ref().map(|f| {
            let source = f.workspace.take(1, bytes)?;
            let cache = f.workspace.take(0, bytes)?;
            let mirror = f.workspace.take(0, mirror_bytes)?;
            let previews = f.workspace.take(0, preview_bytes)?;
            Ok::<_, protocol::BudgetExceeded>((source, cache, mirror, previews))
        }).transpose();
        let owners = match source_and_cache { Ok(owners) => owners, Err(_) => { self.fail_queue_budget(); return; } };
        let running_key = self.running.as_ref().filter(|run| run.admission_open).map(|run| run.key.clone());
        let running_prompt_id = self.running.as_ref().map(|run| run.prompt_id.clone());
        let queued: Vec<_> = self.queued.iter().map(queued_prompt_view).collect();
        let parent_input_pending = queued.iter().any(|row| !row.leased);
        let event = SessionEvent::PromptQueueState { running_prompt_id, running_key, queued };
        let (source_cache, mirror, preview_hold) = if let Some((source, cache, mirror, previews)) = owners {
            (Some((source, cache)), Some(mirror), Some(previews))
        } else { (None, None, None) };
        let SessionEvent::PromptQueueState { running_prompt_id, running_key, queued } = &event else { unreachable!() };
        self.hub.parent_input.set_pending(parent_input_pending);
        self.hub.admission.set_queue(running_prompt_id.clone(), running_key.clone(), parent_input_pending, !self.queued.is_empty(), mirror);
        let previews = queued.iter().map(|row| row.preview.clone()).collect();
        *self.hub.queue_preview.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(super::QueuePreviews { rows: previews, _funding: preview_hold });
        let result = if let Some((source, cache)) = source_cache {
            let cached = event.clone();
            let result = self.turn_ctx.events.send_queue_prepaid(event, source, self.queue_funding.as_mut().expect("paid queue"));
            if result.is_ok() { self.last_queue_state = Some((cached, cache)); }
            result
        } else { self.turn_ctx.events.send(event) };
        if matches!(result, Err(SessionSendError::Budget(_))) { self.fail_queue_budget(); }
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

    fn sampler_gate_closed(&self) -> bool {
        self.running.is_some() || self.holding_release.is_some() || self.local_hold.is_some()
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
        self.active_leases.values().any(|lease| &lease.target == key)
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

    async fn handle_insert_local(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        client_submission: Option<ClientSubmission>,
        accepted_to: oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>,
    ) {
        if self.cancel_episode.is_some() {
            if let Some(submission) = client_submission {
                submission.reclaim();
            }
            let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
            return;
        }
        let (respond_to, _unused) = oneshot::channel();
        let queued = QueuedPrompt {
            prompt_id,
            request: TurnRequest::Prompt { text, image_spans },
            respond_to,
            inject_target: None,
            lease_id: None,
            client_submission,
            accepted_to: Some(accepted_to),
            persisted_prompt_index: None,
            local_only: true,
            release_to_turn: false,
        };
        if self.running.is_some() || self.holding_release.is_some() {
            self.enqueue_queued(queued);
            return;
        }
        self.local_hold = Some(queued.prompt_id.clone());
        self.insert_client_and_start(queued, false).await;
    }

    fn finish_local(
        &mut self,
        prompt_id: String,
        reply: String,
        respond_to: oneshot::Sender<Result<(), String>>,
    ) {
        if !reply.is_empty() {
            let _ = self
                .turn_ctx
                .events
                .send(SessionEvent::TextDelta { text: reply });
        }
        let _ = self
            .turn_ctx
            .events
            .send_turn_ended(&prompt_id, &TurnOutcome::Empty);
        let _ = respond_to.send(Ok(()));
    }

    fn release_local(&mut self, prompt_id: String, start_next: bool) {
        if self.local_hold.as_deref() != Some(prompt_id.as_str()) {
            return;
        }
        self.local_hold = None;
        // An ACP prompt that already passed admission is queued with its client
        // submission still attached. Clearing the hold must insert that row.
        // A `{id}-run` model row has no submission and stays queued when start_next is false.
        let admitted_client = self.queued.front().is_some_and(|row| {
            row.client_submission.is_some() && row.persisted_prompt_index.is_none()
        });
        if start_next || admitted_client {
            self.maybe_start_next();
        }
        self.publish_queue_state();
    }

    async fn handle_skill_client(
        &mut self,
        prompt_id: String,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<ImageSpan>,
        client_submission: ClientSubmission,
        accepted_to: oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) {
        if self.cancel_episode.is_some() {
            client_submission.reclaim();
            let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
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
                },
                respond_to,
                inject_target: None,
                lease_id: None,
                client_submission: Some(client_submission),
                accepted_to: Some(accepted_to),
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
            });
            return;
        }
        let cancel = CancellationToken::new();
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
                client_submission.reclaim();
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                let _ = respond_to.send(outcome);
                return;
            }
        };
        let request = TurnRequest::Skill { name, args, original_input, image_spans };
        let queue_prepared = match self.prepare_queue_change(Some((&prompt_id, &request, false, false)), false) {
            Ok(prepared) => prepared,
            Err(()) => {
                client_submission.reclaim();
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                let _ = respond_to.send(TurnOutcome::Error { message: "content budget exceeded".into() });
                return;
            }
        };
        let completion = match self.turn_ctx.events.prepare_completion(&prompt_id) {
            Ok(prepared) => prepared,
            Err(()) => {
                client_submission.reclaim();
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
                return;
            }
        };
        let index = match self.turn_ctx.chat.reserve_prompt_index().await {
            Ok(index) => index,
            Err(_) => {
                client_submission.reclaim();
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                let _ = respond_to.send(TurnOutcome::Error {
                    message: "prompt was not inserted".into(),
                });
                return;
            }
        };
        let (prepared, meta) = client_submission.into_parts();
        let item = protocol::UserItem {
            content: input.content,
            images: super::commands::image_refs_in_span_order(queue_request_parts(&request).1),
            prompt_index: Some(index),
            skill_invocation: input.skill_invocation,
            created_at: None,
            interjection: false,
            client_message: None,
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
                if self.start_turn_input(
                    prompt_id,
                    TurnStart {
                        request,
                        persisted_prompt_index: Some(index),
                    },
                    respond_to,
                ) {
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

    async fn handle_prompt(
        &mut self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        route: FollowUpRoute,
        respond_to: oneshot::Sender<TurnOutcome>,
        accepted_to: Option<oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>>,
        client_submission: Option<ClientSubmission>,
        start_if_idle: bool,
    ) {
        if self.cancel_episode.is_some() {
            if let Some(submission) = client_submission {
                submission.reclaim();
            }
            if let Some(accepted_to) = accepted_to {
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
            }
            self.capture_submit_during_episode(prompt_id, text, image_spans, respond_to);
            return;
        }
        if let FollowUpRoute::StrictSteer { expected_target } = &route {
            if !self.admit_steer_target(expected_target) {
                if let Some(submission) = client_submission {
                    submission.reclaim();
                }
                if let Some(accepted_to) = accepted_to {
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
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
        let strict_steer = matches!(route, FollowUpRoute::StrictSteer { .. });
        let inject_target = match route {
            FollowUpRoute::Queue | FollowUpRoute::DeferredQueue => None,
            FollowUpRoute::SteerCurrent { expected_target }
            | FollowUpRoute::StrictSteer { expected_target } => self
                .admit_steer_target(&expected_target)
                .then_some(expected_target),
        };
        let request = TurnRequest::Prompt { text, image_spans };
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
        let queue_prepared = match self.prepare_queue_change(Some((&prompt_id, &request, false, false)), false) {
            Ok(prepared) => prepared,
            Err(()) => {
                if let Some(accepted) = accepted_to { let _ = accepted.send(Err(chat::PromptInsertError::NotInserted)); }
                let _ = respond_to.send(TurnOutcome::Error { message: "content budget exceeded".into() });
                return;
            }
        };
        let completion = {
            match self.turn_ctx.events.prepare_completion(&prompt_id) {
                Ok(prepared) => Some(prepared),
                Err(()) => {
                    if let Some(accepted) = accepted_to {
                        let _ = accepted.send(Err(chat::PromptInsertError::NotInserted));
                    }
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                    return;
                }
            }
        };
        if accepted_to.is_some() && !strict_steer {
            let _ = accepted_to.expect("checked reply").send(Err(chat::PromptInsertError::NotInserted));
            let _ = respond_to.send(TurnOutcome::Error { message: "prompt was not inserted".into() });
            return;
        }
        if let Some(accepted_to) = accepted_to {
            if strict_steer {
                if accepted_to.send(Ok(chat::PromptAccepted {
                    message_id: prompt_id.clone(), prompt_id: prompt_id.clone(), history_epoch: 0,
                })).is_err() {
                    let _ = respond_to.send(TurnOutcome::Error { message: "prompt was not inserted".into() });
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
        if let Some(completion) = completion {
            completion.commit();
        }
        if self.sampler_gate_closed() || !start_if_idle {
            self.enqueue_prompt(prompt_id, request, respond_to, inject_target);
            return;
        }
        if self.start_turn(prompt_id, request, respond_to) {
            if self.waiting_user {
                let _ = self.consume_waiting_question().await;
            }
            self.publish_queue_state();
        }
    }

    async fn drain_pending_client_insert(&mut self) {
        self.client_insert_pending = false;
        if self.running.is_some() || self.queue_edit_hold.is_some() || self.local_hold.is_some() {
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
        self.start_next_queued();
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
        } = request
        else {
            let _ = respond_to.send(TurnOutcome::Error {
                message: "prompt was not inserted".into(),
            });
            return;
        };
        let Some(submission) = client_submission else {
            let _ = respond_to.send(TurnOutcome::Error {
                message: "prompt was not inserted".into(),
            });
            return;
        };
        let Some(accepted_to) = accepted_to else {
            submission.reclaim();
            let _ = respond_to.send(TurnOutcome::Error {
                message: "prompt was not inserted".into(),
            });
            return;
        };
        self.handle_skill_client(
            prompt_id,
            name,
            args,
            original_input,
            image_spans,
            submission,
            accepted_to,
            respond_to,
        )
        .await;
    }

    async fn insert_client_and_start(&mut self, mut queued: QueuedPrompt, already_queued: bool) {
        let Some(submission) = queued.client_submission.take() else {
            self.queued.push_front(queued);
            self.start_next_queued();
            return;
        };
        if self.turn_ctx.sampling_blocked && self.running.is_none() {
            if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) { self.local_hold = None; }
            submission.reclaim();
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
            }
            let _ = queued.respond_to.send(TurnOutcome::Error {
                message: "model switch failed".into(),
            });
            return;
        }
        if !turn_request_spans_ok(&queued.request) {
            if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) { self.local_hold = None; }
            submission.reclaim();
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
            }
            let _ = queued.respond_to.send(TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            });
            return;
        }
        let TurnRequest::Prompt { text, image_spans } = &queued.request else {
            if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) { self.local_hold = None; }
            submission.reclaim();
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
            }
            let _ = queued.respond_to.send(TurnOutcome::Error {
                message: "prompt was not inserted".into(),
            });
            return;
        };
        let queue_prepared = match if already_queued { Ok(None) } else { self.prepare_queue_change(Some((&queued.prompt_id, &queued.request, queued.local_only, queued.release_to_turn)), false) } {
            Ok(prepared) => prepared,
            Err(()) => {
                if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) { self.local_hold = None; }
                submission.reclaim();
                if let Some(accepted) = queued.accepted_to.take() { let _ = accepted.send(Err(chat::PromptInsertError::NotInserted)); }
                let _ = queued.respond_to.send(TurnOutcome::Error { message: "content budget exceeded".into() });
                return;
            }
        };
        let completion = match self.turn_ctx.events.prepare_completion(&queued.prompt_id) {
            Ok(prepared) => prepared,
            Err(()) => {
                if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) { self.local_hold = None; }
                submission.reclaim();
                if let Some(accepted) = queued.accepted_to.take() {
                    let _ = accepted.send(Err(chat::PromptInsertError::NotInserted));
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
                    if self.local_hold.as_deref() == Some(queued.prompt_id.as_str()) { self.local_hold = None; }
                    submission.reclaim();
                    if let Some(accepted) = queued.accepted_to.take() {
                        let _ = accepted.send(Err(chat::PromptInsertError::NotInserted));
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
                submission.reclaim();
                if let Some(accepted_to) = queued.accepted_to.take() {
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                let _ = queued.respond_to.send(TurnOutcome::Error {
                    message: "prompt was not inserted".into(),
                });
                return;
            }
        };
        let (prepared, meta) = submission.into_parts();
        let item = protocol::UserItem {
            content: text,
            images: super::commands::image_refs_in_span_order(&image_spans),
            prompt_index: Some(index),
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
        };
        match self
            .turn_ctx
            .chat
            .append_client_user(item, prepared, meta)
            .await
        {
            Ok(mut accepted) => {
                completion.commit();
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
                self.commit_queue_change(queue_prepared);
                if self.waiting_user && !queued.local_only {
                    let _ = self.consume_waiting_question().await;
                }
                if queued.local_only {
                    let echo = match &queued.request {
                        TurnRequest::Prompt { text, .. } => text.clone(),
                        TurnRequest::Skill { original_input, .. } => original_input.clone(),
                    };
                    let prompt_id = queued.prompt_id.clone();
                    let generation = self.allocate_turn_generation();
                    if !self.turn_ctx.events.set_turn_generation(&prompt_id, generation) {
                        if self.local_hold.as_deref() == Some(prompt_id.as_str()) {
                            self.local_hold = None;
                        }
                        let outcome = TurnOutcome::Error { message: "completion source unavailable".into() };
                        self.complete_before_start(&prompt_id, &outcome);
                        let _ = queued.respond_to.send(outcome);
                        return;
                    }
                    if self.local_hold.is_none() {
                        self.local_hold = Some(prompt_id.clone());
                    }
                    let _ = self.turn_ctx.events.send(SessionEvent::PromptStarted {
                        prompt_id: prompt_id.clone(),
                        text: echo,
                        skill_name: None,
                    });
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
                if self.start_turn_input(
                    queued.prompt_id,
                    TurnStart {
                        request: queued.request,
                        persisted_prompt_index: Some(index),
                    },
                    queued.respond_to,
                ) {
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
        let Some(index) = self.queued.iter().position(|row| row.prompt_id == prompt_id && row.lease_id.is_none() && row.inject_target.is_none()) else { return; };
        let Ok(prepared) = self.prepare_queue_change(None, false) else { return; };
        self.commit_queue_change(prepared);
        self.queued[index].inject_target = Some(expected_target);
        self.publish_queue_state();
    }

    fn lease_pending_steers(
        &mut self,
        target: TurnKey,
        respond_to: oneshot::Sender<Option<SteerLease>>,
        allow: bool,
        close_if_empty: bool,
    ) {
        if respond_to.is_closed() { return; }
        if !allow || !self.admit_steer_target(&target) {
            if close_if_empty {
                self.close_injection(&target);
            }
            let _ = respond_to.send(None);
            return;
        }
        let matches_row = |row: &&QueuedPrompt| row.client_submission.is_none()
            && row.inject_target.as_ref() == Some(&target) && row.lease_id.is_none()
            && self.queue_edit_hold.as_deref() != Some(row.prompt_id.as_str());
        let count = self.queued.iter().filter(matches_row).count();
        let payload_bytes = std::mem::size_of::<SteerLease>() + target.prompt_id.len()
            + self.queued.iter().filter(matches_row).map(|row| {
                queue_row_bytes(&row.prompt_id, &row.request) - std::mem::size_of::<QueuedPromptView>()
                    - preview_line(queue_request_parts(&row.request).0, 80).len() + std::mem::size_of::<SteerPayload>()
            }).sum::<usize>();
        let budget = self.turn_ctx.events.queue_budget();
        let funding = match budget.as_ref().map(|b| b.try_reserve(0, payload_bytes)).transpose() {
            Ok(hold) => hold,
            Err(_) => {
                if count == 0 && close_if_empty { self.close_injection(&target); }
                let _ = respond_to.send(None);
                return;
            }
        };
        let lease_id = self.next_lease_id;
        if count == 0 {
            self.next_lease_id = self.next_lease_id.saturating_add(1);
            if close_if_empty { self.close_injection(&target); }
            let _ = respond_to.send(Some(SteerLease { lease_id, target, items: Vec::new(), _funding: funding, return_lease: None }));
            return;
        }
        let queue_prepared = match self.prepare_queue_change(None, true) {
            Ok(prepared) => prepared,
            Err(()) => { let _ = respond_to.send(None); return; }
        };
        // The successful resolution event is prepared before granting the
        // lease, alongside the cancel/drain queue-state obligations.
        let map_funding = match budget.as_ref().map(|b| b.try_reserve(0, std::mem::size_of::<ActiveSteerLease>() + target.prompt_id.len() + count * std::mem::size_of::<super::events::PreparedSessionEvent>())).transpose() {
            Ok(hold) => hold, Err(_) => { let _ = respond_to.send(None); return; }
        };
        let mut prepared = Vec::with_capacity(if budget.is_some() { count } else { 0 });
        if let Some(budget) = &budget {
            for row in self.queued.iter().filter(matches_row) {
                let source = match budget.try_reserve(1, std::mem::size_of::<SessionEvent>() + row.prompt_id.len() + queue_request_parts(&row.request).0.len()) {
                    Ok(source) => source, Err(_) => { let _ = respond_to.send(None); return; }
                };
                let event = SessionEvent::PromptSteered { prompt_id: row.prompt_id.clone(), text: queued_text(row) };
                match self.turn_ctx.events.prepare_event_reserved(event, Some(source)) {
                    Ok(event) => prepared.push(event), Err(_) => { let _ = respond_to.send(None); return; }
                }
            }
        }
        self.commit_queue_change(queue_prepared);
        self.next_lease_id = self.next_lease_id.saturating_add(1);
        let mut items = Vec::with_capacity(count);
        for row in &mut self.queued {
            if row.client_submission.is_none() && row.inject_target.as_ref() == Some(&target)
                && row.lease_id.is_none() && self.queue_edit_hold.as_deref() != Some(row.prompt_id.as_str()) {
                row.lease_id = Some(lease_id);
                items.push(SteerPayload { prompt_id: row.prompt_id.clone(), text: queued_text(row), image_spans: queued_image_spans(row) });
            }
        }
        self.active_leases.insert(lease_id, ActiveSteerLease { target: target.clone(), prepared, _funding: map_funding });
        self.publish_queue_state();
        let _ = respond_to.send(Some(SteerLease {
            lease_id,
            target,
            items,
            _funding: funding,
            return_lease: Some(super::commands::SteerLeaseReturn { sender: self.cmd_tx.downgrade(), lease_id, armed: true }),
        }));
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
                let result = if self.turn_ctx.events.queue_budget().is_some() {
                    match lease.prepared.iter().position(|event| event.steered_prompt_id() == Some(row.prompt_id.as_str())) {
                        Some(index) => lease.prepared.remove(index).send(),
                        None => Err(SessionSendError::Budget(SessionEvent::PromptSteered { prompt_id: String::new(), text: String::new() })),
                    }
                } else {
                    self.turn_ctx.events.send(SessionEvent::PromptSteered { prompt_id: row.prompt_id.clone(), text: queued_text(&row) })
                };
                self.turn_ctx.events.finish_before_start(&row.prompt_id);
                if matches!(result, Err(SessionSendError::Budget(_))) {
                    self.turn_ctx.events.note_budget_failure();
                    self.signal_cancel_worker();
                    let _ = row.respond_to.send(TurnOutcome::Error {
                        message: "content budget exceeded".into(),
                    });
                } else {
                    let _ = row.respond_to.send(TurnOutcome::Steered {
                        target_prompt_id: target_prompt_id.clone(),
                    });
                }
            } else {
                index += 1;
            }
        }
        let pending = self
            .running
            .as_ref()
            .filter(|run| &run.key == target)
            .and_then(|run| run.pending.clone());
        for row in &mut self.queued {
            if row.lease_id == Some(lease_id) {
                row.lease_id = None;
                if pending.is_none() {
                    row.inject_target = None;
                }
            }
        }
        if self.has_active_lease_for_key(target) {
            self.publish_queue_state();
            return false;
        }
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

    fn complete_queued(&mut self, mut queued: QueuedPrompt, outcome: TurnOutcome) {
        let accepted = queued.persisted_prompt_index.is_some()
            || (queued.client_submission.is_none() && queued.accepted_to.is_none());
        if accepted {
            self.complete_before_start(&queued.prompt_id, &outcome);
        }
        if queued.persisted_prompt_index.is_none() {
            if let Some(submission) = queued.client_submission.take() {
                submission.reclaim();
            }
            if let Some(accepted_to) = queued.accepted_to.take() {
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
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
        let _ = queued.respond_to.send(outcome);
    }

    fn complete_before_start(&self, prompt_id: &str, outcome: &TurnOutcome) {
        if self
            .turn_ctx
            .events
            .send(SessionEvent::PromptCompletedBeforeStart {
                prompt_id: prompt_id.to_owned(),
                outcome: outcome.clone(),
            })
            .is_err()
        {
            // The actor has sealed this not-started operation. Any unused
            // funding can retire; no physical frame was created.
            self.turn_ctx.events.finish_before_start(prompt_id);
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
            if queued.persisted_prompt_index.is_some()
                || (queued.client_submission.is_none() && queued.accepted_to.is_none())
            {
                self.complete_before_start(&queued.prompt_id, &TurnOutcome::Cancelled);
            }
            restored.push(RestoredQueueItem {
                prompt_id: queued.prompt_id.clone(),
                text: queued_text(&queued),
                image_spans: queued_image_spans(&queued),
            });
            if queued.persisted_prompt_index.is_none() {
                if let Some(submission) = queued.client_submission.take() {
                    submission.reclaim();
                }
                if let Some(accepted_to) = queued.accepted_to.take() {
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
            }
            let _ = queued.respond_to.send(TurnOutcome::Cancelled);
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
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    if let Some(accepted_to) = accepted_to {
                        let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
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

    fn start_turn(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) -> bool {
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
        self.turn_ctx.events.clear_budget_failure();
        let request = &start_input.request;
        if self
            .unavailable_providers()
            .contains(&self.turn_ctx.route_name)
        {
            let outcome = TurnOutcome::Error {
                message: "provider is disabled".into(),
            };
            self.complete_before_start(&prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        if self.turn_ctx.sampling_blocked {
            let outcome = TurnOutcome::Error {
                message: "model switch failed".into(),
            };
            self.complete_before_start(&prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            self.fail_blocked_queue();
            return false;
        }
        if !turn_request_spans_ok(request) {
            let outcome = TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            };
            self.complete_before_start(&prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        let generation = self.allocate_turn_generation();
        if self.turn_ctx.events.is_reliable()
            && !self.turn_ctx.events.set_turn_generation(&prompt_id, generation)
        {
            let outcome = TurnOutcome::Error { message: "completion source unavailable".into() };
            self.complete_before_start(&prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
        let (text, skill_name) = match request {
            TurnRequest::Prompt { text, .. } => (text.clone(), None),
            TurnRequest::Skill {
                name,
                original_input,
                ..
            } => (original_input.clone(), Some(name.clone())),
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
            let _ = respond_to.send(outcome);
            return false;
        }
        let mirror_hold = match self.queue_funding.as_ref().map(|funding| funding.workspace.take(0, prompt_id.len())).transpose() {
            Ok(hold) => hold,
            Err(_) => {
                let outcome = TurnOutcome::Error { message: "content budget exceeded".into() };
                let _ = self.turn_ctx.events.send_turn_ended(&prompt_id, &outcome);
                let _ = respond_to.send(outcome);
                return false;
            }
        };
        self.hub.admission.note_prompt_started(&prompt_id, mirror_hold);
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
            if let Err(message) = check(&self.turn_ctx.provider_scope) {
                let outcome = TurnOutcome::Error { message };
                self.emit_stopped(&prompt_id, &outcome);
                let _ = self
                    .turn_ctx
                    .events
                    .send_turn_ended(&prompt_id.clone(), &outcome);
                let _ = respond_to.send(outcome.clone());
                self.fail_queue(outcome);
                self.publish_queue_state();
                return false;
            }
        }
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
        });
        let _ = start_tx.send(());
        self.phase = CoreTurnPhase::Executing;
        true
    }

    fn start_released_queue(&mut self, start: bool) {
        let selected = self.release_selected.take();
        if !start { return; }
        if let Some(selected) = selected {
            if self.move_queued_to_front(&selected) { self.start_next_queued(); }
        } else {
            self.maybe_start_next();
        }
    }

    /// Every worker end, including cancel, walks the same phase. Native has no
    /// commit queue, so CommittingConfig advances immediately and may start the
    /// next turn. Reliable mode holds that start until ReleaseTurn.
    fn finish_worker(&mut self, prompt_id: String, start_next: bool) {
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
        self.start_released_queue(start_next);
    }

    fn release_turn(&mut self, prompt_id: String) {
        if self.holding_release.as_deref() == Some(prompt_id.as_str()) {
            let start = self.release_starts_queue;
            self.holding_release = None;
            self.release_starts_queue = false;
            self.phase = CoreTurnPhase::Idle;
            self.start_released_queue(start);
            self.publish_queue_state();
            return;
        }
        self.released_turns.insert(prompt_id);
    }

    async fn refresh_live_epoch(&self) {
        if let Ok(epoch) = self.turn_ctx.chat.history_epoch().await {
            self.turn_ctx.events.set_history_epoch(epoch);
        }
    }

    fn emit_stopped(&self, prompt_id: &str, outcome: &TurnOutcome) {
        let cause = self
            .turn_ctx
            .events
            .take_stop_cause()
            .unwrap_or_else(|| stop_cause_from_outcome(outcome));
        let _ = self.turn_ctx.events.send(SessionEvent::Stopped {
            prompt_id: prompt_id.to_string(),
            cause,
        });
    }

    fn start_next_queued(&mut self) {
        if self.waiting_user || self.holding_release.is_some() || self.local_hold.is_some() {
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
        if let Some(index) = next.persisted_prompt_index {
            let started = self.start_turn_input(
                next.prompt_id,
                TurnStart {
                    request: next.request,
                    persisted_prompt_index: Some(index),
                },
                next.respond_to,
            );
            if started {
                self.publish_queue_state();
            } else {
                self.publish_queue_state();
                if self.turn_ctx.events.budget_failed() {
                    self.maybe_start_next();
                }
            }
            return;
        }
        if !self.start_turn(next.prompt_id, next.request, next.respond_to) {
            self.publish_queue_state();
            if self.turn_ctx.events.budget_failed() {
                self.maybe_start_next();
            }
        }
    }

    fn maybe_start_next(&mut self) {
        if self.holding_release.is_some() || self.local_hold.is_some() || self.waiting_user {
            return;
        }
        if self.queue_edit_hold.is_none() && self.running.is_none() {
            self.start_next_queued();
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

    fn accept_skill_prompt(
        &mut self,
        prompt_id: String,
        request: TurnRequest,
        respond_to: oneshot::Sender<TurnOutcome>,
        start_if_idle: bool,
    ) {
        let queue_prepared = match self.prepare_queue_change(Some((&prompt_id, &request, false, false)), false) {
            Ok(prepared) => prepared,
            Err(()) => {
                let _ = respond_to.send(TurnOutcome::Error { message: "content budget exceeded".into() });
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
        } else if self.start_turn(prompt_id, request, respond_to) {
            self.publish_queue_state();
        }
    }

    fn publish_queued_notice(&mut self, prompt_id: &str, request: &TurnRequest) -> bool {
        let text = queue_request_parts(request).0;
        let bytes = std::mem::size_of::<SessionEvent>() + prompt_id.len() + preview_line(text, 80).len();
        let source = match self.queue_funding.as_ref().map(|funding| funding.workspace.take(1, bytes)).transpose() {
            Ok(source) => source, Err(_) => return false,
        };
        let event = SessionEvent::PromptQueued { prompt_id: prompt_id.to_owned(), preview: first_line_truncated(text, 80) };
        if let Some(source) = source {
            self.turn_ctx.events.send_queue_prepaid(event, source, self.queue_funding.as_mut().expect("queue admission")).is_ok()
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
        if !turn_request_spans_ok(&request) {
            let _ = respond_to.send(TurnOutcome::Error {
                message: "image attachment state invalid".into(),
            });
            return false;
        }
        if !self.publish_queued_notice(&prompt_id, &request) {
            let outcome = TurnOutcome::Error { message: "content budget exceeded".into() };
            self.complete_before_start(&prompt_id, &outcome);
            let _ = respond_to.send(outcome);
            return false;
        }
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
        };
        if prompt.inject_target.is_some() {
            let index = self.steer_insert_index();
            self.queued.insert(index, prompt);
        } else {
            self.queued.push_back(prompt);
        }
        self.publish_queue_state();
        true
    }

    fn enqueue_queued(&mut self, mut prompt: QueuedPrompt) {
        let prepared = match self.prepare_queue_change(Some((&prompt.prompt_id, &prompt.request, prompt.local_only, prompt.release_to_turn)), false) {
            Ok(prepared) => prepared,
            Err(()) => {
                if let Some(submission) = prompt.client_submission.take() { submission.reclaim(); }
                if let Some(accepted) = prompt.accepted_to.take() { let _ = accepted.send(Err(chat::PromptInsertError::NotInserted)); }
                let _ = prompt.respond_to.send(TurnOutcome::Error { message: "content budget exceeded".into() });
                return;
            }
        };
        self.commit_queue_change(prepared);
        if !self.publish_queued_notice(&prompt.prompt_id, &prompt.request) {
            if let Some(submission) = prompt.client_submission.take() { submission.reclaim(); }
            if let Some(accepted) = prompt.accepted_to.take() { let _ = accepted.send(Err(chat::PromptInsertError::NotInserted)); }
            let _ = prompt.respond_to.send(TurnOutcome::Error { message: "content budget exceeded".into() });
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
        taken
    }

    fn queue_remove(&mut self, prompt_id: String) {
        if self.row_is_leased(&prompt_id) {
            return;
        }
        let was_held = self.queue_edit_hold.as_deref() == Some(prompt_id.as_str());
        if let Some(queued) = self.take_queued(&prompt_id) {
            self.complete_queued(queued, TurnOutcome::Cancelled);
            self.publish_queue_state();
            if was_held {
                self.maybe_start_next();
                self.publish_queue_state();
            }
        }
    }

    fn queue_take(&mut self, prompt_id: String, respond_to: oneshot::Sender<Option<String>>) {
        if self.row_is_leased(&prompt_id) {
            let _ = respond_to.send(None);
            return;
        }
        let was_held = self.queue_edit_hold.as_deref() == Some(prompt_id.as_str());
        if let Some(queued) = self.take_queued(&prompt_id) {
            let text = queued_text(&queued);
            self.complete_queued(queued, TurnOutcome::Cancelled);
            self.publish_queue_state();
            if was_held {
                self.maybe_start_next();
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
        let step = delta.clamp(-1, 1);
        if step == 0 {
            return;
        }
        let target = idx as i32 + step;
        if target < 0 || target >= self.queued.len() as i32 {
            return;
        }
        let Ok(prepared) = self.prepare_queue_change(None, false) else { return; };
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

    fn queue_send_now(&mut self, prompt_id: String, start_if_idle: bool) {
        if self.queue_edit_hold.as_deref() == Some(prompt_id.as_str()) {
            self.queue_edit_hold = None;
        }
        if self.row_is_leased(&prompt_id) {
            return;
        }
        if !self
            .queued
            .iter()
            .any(|prompt| prompt.prompt_id == prompt_id)
        {
            return;
        }
        let Ok(prepared) = self.prepare_queue_change(None, false) else { return; };
        self.commit_queue_change(prepared);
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
            self.start_next_queued();
            self.publish_queue_state();
        }
    }

    fn queue_begin_edit(&mut self, prompt_id: String) {
        let exists = self
            .queued
            .iter()
            .any(|prompt| prompt.prompt_id == prompt_id);
        if exists && !self.row_is_leased(&prompt_id) {
            self.queue_edit_hold = Some(prompt_id);
        }
    }

    fn queue_abort_edit(&mut self, drain: bool) {
        self.queue_edit_hold = None;
        if drain {
            self.maybe_start_next();
        }
        self.publish_queue_state();
    }

    fn queue_edit(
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
            self.maybe_start_next();
            self.publish_queue_state();
            return;
        }
        let candidate = TurnRequest::Prompt { text, image_spans };
        let prepared = match self.prepare_queue_change(Some((&prompt_id, &candidate, false, false)), false) {
            Ok(prepared) => prepared,
            Err(()) => { return; }
        };
        let TurnRequest::Prompt { text, image_spans } = candidate else { unreachable!() };
        self.commit_queue_change(prepared);
        let Some(row) = self
            .queued
            .iter_mut()
            .find(|prompt| prompt.prompt_id == prompt_id)
        else {
            let released_hold = self.queue_edit_hold.as_deref() == Some(prompt_id.as_str());
            if released_hold {
                self.queue_edit_hold = None;
            }
            if drain || released_hold {
                self.maybe_start_next();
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
        }
        self.publish_queue_state();
        self.queue_edit_hold = None;
        if drain {
            self.maybe_start_next();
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
        let quiet_drop = drop_queue && quiet_drop;
        if !drop_queue {
            self.queue_edit_hold = None;
        }
        if self.running.is_none() {
            self.local_hold = None;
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

    async fn complete_running_turn(&mut self) -> bool {
        let Some(mut run) = self.running.take() else {
            return false;
        };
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
        let mut outcome = Self::reject_steered_turn_ended(
            run.finished_outcome
                .take()
                .unwrap_or(TurnOutcome::Cancelled),
        );
        let mut pause_queue = false;
        if let TurnOutcome::WaitingUser {
            question_id,
            message,
        } = &outcome
        {
            let question_id = question_id.clone();
            let message = message.clone();
            if write_waiting_mirror(&self.turn_ctx.chat.path(), &question_id, &message).is_ok() {
                self.waiting_user = true;
                pause_queue = true;
            } else {
                let _ = self.consume_waiting_question().await;
                outcome = TurnOutcome::Error {
                    message: "failed to record the pending question".into(),
                };
            }
        }
        self.turn_ctx.emit_usage().await;
        await_inject_pause(&self.turn_ctx, |pause| pause.after_usage.clone()).await;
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
                    self.replace_route_catalog(routes, default_thinking_level, origins);
                    let _ = respond_to.send(());
                }
                other => self.deferred.push_back(other),
            }
        }
        self.commit_pending_config().await;
        self.committing_prompt = None;
        self.emit_stopped(&run.prompt_id, &outcome);
        let _ = self
            .turn_ctx
            .events
            .send_turn_ended(&run.prompt_id.clone(), &outcome);
        if let Some(reply) = run.prompt_reply.take() {
            let _ = reply.send(outcome);
        }
        self.ack_finished_cancel_episode(&mut run.cancel_acks);
        if matches!(
            pending,
            PendingTurnTransition::Shutdown | PendingTurnTransition::Delete
        ) || self.exit_after_transition
        {
            self.shutdown_session().await;
            return true;
        }
        self.flush_pending_skills_reload();
        match pending {
            PendingTurnTransition::QueueSendNow { prompt_id } => {
                self.release_selected = Some(prompt_id);
                self.finish_worker(run.prompt_id.clone(), true);
            }
            PendingTurnTransition::Finish | PendingTurnTransition::TerminalError => {
                self.finish_worker(run.prompt_id.clone(), !pause_queue);
            }
            PendingTurnTransition::Cancel {
                drop_queue: false, ..
            } => {
                self.finish_worker(
                    run.prompt_id.clone(),
                    self.turn_ctx.resume_queue_after_cancel,
                );
            }
            PendingTurnTransition::Cancel {
                drop_queue: true, ..
            } => {
                self.finish_worker(run.prompt_id.clone(), false);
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
        self.shutdown_session().await;
        true
    }

    async fn shutdown_running(&mut self) {
        let Some(mut run) = self.running.take() else {
            return;
        };
        run.cancel.cancel();
        if let Ok(guard) = self.turn_ctx.current_request_id.lock() {
            if let Some(request_id) = guard.as_ref() {
                self.turn_ctx.sampler.cancel(request_id);
            }
        }
        self.turn_ctx.bridge.kill_foreground_bash();
        let defer_abort = self.active_leases.values().any(|lease| lease.target == run.key);
        if !defer_abort {
            run.worker_abort.abort();
            run.supervisor_join.abort();
        }
        let _ = run.supervisor_join.await;
        let outcome = TurnOutcome::Error {
            message: super::SHUTDOWN_TURN_ERROR.into(),
        };
        self.turn_ctx.emit_usage().await;
        self.emit_stopped(&run.prompt_id, &outcome);
        let _ = self
            .turn_ctx
            .events
            .send_turn_ended(&run.prompt_id, &outcome);
        if let Some(reply) = run.prompt_reply.take() {
            let _ = reply.send(outcome);
        }
        self.ack_finished_cancel_episode(&mut run.cancel_acks);
    }

    fn note_shutdown_reply(&mut self, respond_to: oneshot::Sender<Result<(), String>>) {
        if self.shutdown_finished {
            let _ = respond_to.send(Ok(()));
            return;
        }
        self.shutdown_replies.push(respond_to);
    }

    fn answer_snapshot(&self, respond_to: oneshot::Sender<Result<ChildSessionConfig, String>>) {
        let _ = respond_to.send(self.child_snapshot());
    }

    async fn answer_mark_subagent_taint(
        &self,
        reason: String,
        rollback: bool,
        preserve: Option<u64>,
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
            let result = self.turn_ctx.rewind.mark_open_subagent(&reason);
            let _ = respond_to.send(result);
            return;
        }
        self.turn_ctx
            .rewind
            .clear_open_subagent_taint_unless(preserve);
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

    async fn append_subagent_notice(
        &self,
        notice: protocol::SubagentNoticeDraft,
        before_announce: Option<Box<dyn FnOnce() + Send + Sync>>,
        respond_to: oneshot::Sender<Result<protocol::SubagentNoticeReceipt, String>>,
    ) {
        if self.hub.take_injected_notice_failure() {
            let _ = respond_to.send(Err("injected notice failure".into()));
            return;
        }
        let agent_id = notice.agent_id.clone();
        match self.turn_ctx.chat.append_subagent_notice(notice).await {
            Ok(receipt) => {
                let hold = self
                    .hub
                    .notice_hold
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(hold) = hold {
                    hold.persisted.notify_waiters();
                    hold.release.notified().await;
                }
                // Persist, then aggregate status, then queue the notice, then wake.
                // Status and the queue share one lock so a poller cannot see a
                // terminal status before the notice is claimable.
                let publish = before_announce;
                self.hub
                    .notices
                    .announce_after(receipt.notice_seq, &agent_id, move || {
                        if let Some(publish) = publish {
                            publish();
                        }
                    });
                let announced = self
                    .hub
                    .announce_hold
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(announced) = announced {
                    announced.announced.notify_waiters();
                    announced.release.notified().await;
                }
                let _ = respond_to.send(Ok(receipt));
            }
            Err(error) => {
                let _ = respond_to.send(Err(error.to_string()));
            }
        }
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
        if start_if_idle
            && self.turn_ctx.sampling_blocked
            && self.running.is_none()
            && self.holding_release.is_none()
            && self.local_hold.is_none()
        {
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
            FollowUpRoute::Queue | FollowUpRoute::DeferredQueue => None,
            FollowUpRoute::SteerCurrent { expected_target }
            | FollowUpRoute::StrictSteer { expected_target } => self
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
        let queue_prepared = match self.prepare_queue_change(Some((&prompt_id, &request, false, false)), false) {
            Ok(prepared) => prepared,
            Err(()) => {
                let _ = accept.send(Err("content budget exceeded".into()));
                let _ = respond_to.send(TurnOutcome::Error { message: "content budget exceeded".into() });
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
        let registered = if self.running.is_none()
            && self.holding_release.is_none()
            && self.local_hold.is_none()
            && start_if_idle
        {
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
                        client_message: None,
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
        if self.sampler_gate_closed() || !start_if_idle {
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
        let definition = self.agent.definition.clone();
        let policy = self.turn_ctx.policy.clone();
        let skills = self.turn_ctx.extensions.skills_config();
        let discovery_roots = self.turn_ctx.extensions.discovery_roots();
        let max_turns = 100;
        let auto_compact_threshold_percent = self.turn_ctx.sampler.auto_compact_threshold_percent();
        let mut reload_spec = match &self.reload_seed {
            Some(seed) => seed.clone(),
            None => self.ephemeral_reload_spec(&route),
        };
        reload_spec.version = 1;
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
            thinking_level: thinking,
            policy,
            mcp_servers: self.mcp_servers.clone(),
            skills,
            discovery_roots,
            auto_compact_threshold_percent,
            max_turns,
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
        let mut spec = PersistedChildConfig {
            version: 1,
            cwd: self.turn_ctx.cwd.clone(),
            definition: PersistedAgentDefinition::from_definition(&self.agent.definition),
            policy: PersistedSessionPolicy::from_policy(&self.turn_ctx.policy),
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

            SessionCommand::SubmitSubagentPrompt {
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
                if let Some(submission) = client_submission {
                    submission.reclaim();
                }
                if let Some(accepted_to) = accepted_to {
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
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
            SessionCommand::ConfirmShutdown { respond_to } => {
                self.shutdown_replies.push(respond_to);
            }
            SessionCommand::GetItemsOwned { respond_to } => {
                let _ = respond_to.send(Err("session shut down".into()));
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
            SessionCommand::AppendSubagentNotice { respond_to, .. } => {
                let _ = respond_to.send(Err("session shut down".into()));
            }
            SessionCommand::InsertLocal {
                client_submission,
                accepted_to,
                ..
            } => {
                if let Some(submission) = client_submission {
                    submission.reclaim();
                }
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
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
                client_submission.reclaim();
                let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                let _ = respond_to.send(TurnOutcome::Cancelled);
            }
            _ => {}
        }
    }

    async fn shutdown_session(&mut self) {
        if self.shutdown_finished {
            return;
        }
        self.shutdown_finished = true;
        let hold = self
            .shutdown_test_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut failure = None;
        if let Some(hold) = hold {
            hold.started.notify_one();
            hold.release.notified().await;
            failure = hold.fail_with;
        }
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
        self.turn_ctx.bridge.kill_all_background().await;
        self.discard_unprocessed();
        if let Some(reply) = self.delete_reply.take() {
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
            let result = if let Some(hook) = hook {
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
            };
            let _ = reply.send(result);
        }
        if let Some(ledger) = &self.turn_ctx.changes {
            ledger.wait_saves().await;
        }
        let result = match failure {
            Some(message) => Err(message),
            None => Ok(()),
        };
        for reply in self.shutdown_replies.drain(..) {
            let _ = reply.send(result.clone());
        }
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
                        Some(SessionCommand::AppendSubagentNotice {
                            notice,
                            before_announce,
                            respond_to,
                        }) => {
                            self.append_subagent_notice(notice, before_announce, respond_to)
                                .await;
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

    fn committed_config(&self) -> super::CommittedConfig {
        let endpoint =
            super::in_effect_endpoint(&self.turn_ctx.sampler, self.turn_ctx.accepts_images);
        self.committed_config_with_endpoint(
            endpoint,
            self.unavailable_providers(),
            self.turn_ctx.routes.clone(),
        )
    }

    fn committed_config_with_endpoint(
        &self,
        endpoint: sampler::EndpointUpdate,
        disabled: std::collections::BTreeSet<String>,
        routes: Vec<super::RouteSnapshot>,
    ) -> super::CommittedConfig {
        let mode = if self.turn_ctx.permission.bypass() {
            super::PermissionMode::Bypass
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
            },
            routes,
            effort: self.stored_thinking(),
            mode,
            context_window: self.turn_ctx.sampler.context_window(),
            max_output: self.turn_ctx.sampler.max_completion_tokens(),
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
                let config =
                    self.committed_config_with_endpoint(endpoint, disabled.clone(), routes);
                self.turn_ctx
                    .events
                    .prepare_event_reserved(
                        SessionEvent::ConfigCommitted {
                            config: Box::new(config),
                        },
                        source,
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
            self.committed_config_with_endpoint(endpoint, disabled, self.turn_ctx.routes.clone())
        });
    }

    fn unavailable_providers(&self) -> std::collections::BTreeSet<String> {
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

    fn collect_safe_config_commands(&mut self) {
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
                    self.replace_route_catalog(routes, default_thinking_level, origins);
                    let _ = respond_to.send(());
                }
                other => self.deferred.push_back(other),
            }
        }
    }

    fn config_io_control(&mut self, command: SessionCommand) {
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
            SessionCommand::Cancel {
                drop_queue,
                quiet_drop,
                respond_to,
            } => self.handle_cancel(drop_queue, quiet_drop, respond_to),
            SessionCommand::ReadConfig { respond_to } => {
                let _ = respond_to.send(self.committed_config());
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
                }
                self.deferred.push_front(SessionCommand::Shutdown);
            }
            command @ (SessionCommand::Shutdown | SessionCommand::ConfirmShutdown { .. }) => {
                self.exit_after_transition = true;
                if let Some(running) = &self.running {
                    running.cancel.cancel();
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
                    Some(command) => self.config_io_control(command),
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
        };
        let mut result = self.save_config_state(stored).await.map(|()| {
            self.turn_ctx
                .permission
                .set_bypass(mode == super::PermissionMode::Bypass);
            self.turn_ctx
                .permission
                .set_accept_edits(mode == super::PermissionMode::AcceptEdits);
            self.config_revision = self.config_revision.wrapping_add(1);
            self.fill_config_notification(&mut notification);
            notification.config().clone()
        });
        if result.is_ok() && notification.send().is_err() {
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
    async fn append_config_route(&mut self, route: protocol::RouteItem) -> Result<(), String> {
        let chat = self.turn_ctx.chat.clone();
        let append = chat.append_route(route);
        tokio::pin!(append);
        loop {
            tokio::select! {
                result = &mut append => return result.map_err(|_| "route save failed".to_string()),
                command = self.mailbox.recv(), if self.phase == CoreTurnPhase::CommittingConfig => {
                    match command {
                        Some(command) => self.config_io_control(command),
                        None => return Err("session closed".into()),
                    }
                }
            }
        }
    }

    async fn commit_pending_config(&mut self) {
        let previous_phase = self.phase;
        self.phase = CoreTurnPhase::CommittingConfig;
        loop {
            self.collect_safe_config_commands();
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
                    self.apply_set_route(provider, model, tx).await;
                    rx.await
                        .unwrap_or_else(|_| Err("configuration commit failed".into()))
                }
                super::SessionConfigChange::Effort(level) => {
                    let (tx, rx) = oneshot::channel();
                    self.apply_set_effort(level, tx).await;
                    rx.await
                        .unwrap_or_else(|_| Err("configuration commit failed".into()))
                }
                super::SessionConfigChange::PermissionMode(mode) => {
                    let stored = super::config_commit::StoredConfig {
                        mode,
                        compact_threshold: self.turn_ctx.sampler.auto_compact_threshold_percent(),
                    };
                    match self.save_config_state(stored).await {
                        Ok(()) => {
                            self.turn_ctx
                                .permission
                                .set_bypass(mode == super::PermissionMode::Bypass);
                            self.turn_ctx
                                .permission
                                .set_accept_edits(mode == super::PermissionMode::AcceptEdits);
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
            if result.is_ok() && notification.send().is_err() {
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

    fn route_switch_busy(&self) -> bool {
        self.running.is_some()
            || (self.phase != CoreTurnPhase::CommittingConfig && !self.queued.is_empty())
            || self.skills_reload.is_some()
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
                Some(snapshot.route_name.as_str()),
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
                .update_endpoint_scoped(snapshot.endpoint.clone(), scope.clone())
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
            self.note_windows_and_usage().await;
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
        if self.append_config_route(saved).await.is_err() {
            let _ = respond_to.send(Err("route save failed".into()));
            return;
        }
        let scope = match sampler::derive_provider_scope(
            snapshot.endpoint.api_backend,
            Some(snapshot.route_name.as_str()),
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
            .update_endpoint_scoped(snapshot.endpoint.clone(), scope.clone())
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
        self.note_windows_and_usage().await;
        let _ = respond_to.send(Ok(()));
    }

    /// Returns true when the committed window changed and usage must be refreshed.
    fn note_runtime_windows(&mut self) -> bool {
        let context_window = self.turn_ctx.sampler.context_window();
        let max_completion_tokens = self.turn_ctx.sampler.max_completion_tokens();
        let sampler_model = self.turn_ctx.sampler.model();
        let Some(slot) = self.turn_ctx.live_route.clone() else {
            return false;
        };
        let changed = {
            let mut live = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let aligned = live.endpoint.model == sampler_model && live.model_id == sampler_model;
            if !aligned {
                // A later window belongs to the route only after that route is committed.
                // The first announce is the sampler the session is already executing on.
                if self.windows_announced {
                    return false;
                }
                false
            } else if live.endpoint.context_window == context_window
                && live.endpoint.max_completion_tokens == max_completion_tokens
            {
                false
            } else {
                live.endpoint.context_window = context_window;
                live.endpoint.max_completion_tokens = max_completion_tokens;
                true
            }
        };
        let first = !self.windows_announced;
        if !(changed || first) {
            return false;
        }
        if changed {
            self.publish_live_config();
        }
        self.windows_announced = true;
        let _ = self.turn_ctx.events.send(SessionEvent::ModelWindows {
            context_window,
            max_completion_tokens,
        });
        changed
    }

    async fn note_windows_and_usage(&mut self) {
        if self.note_runtime_windows() {
            self.turn_ctx.emit_usage().await;
        }
    }

    async fn finish_failed_switch(
        &mut self,
        previous: protocol::RouteItem,
        respond_to: oneshot::Sender<Result<(), String>>,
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
        if self.append_config_route(saved).await.is_err() {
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
        let worker_cancel = cancel.clone();
        let join = tokio::spawn(async move {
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
        });
        self.skills_reload = Some(InFlightSkillsReload {
            operation_id,
            epoch,
            cancel,
            join,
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
        use crate::slash_commands::{command_catalog_bytes, command_fields, AvailableCommand};
        let bytes = std::mem::size_of::<SessionEvent>().saturating_add(command_catalog_bytes(command_fields(catalog.skills(), change)));
        let reservation = self.turn_ctx.events.reserve_content(1, bytes).map_err(|_| "content budget exceeded".to_owned())?;
        let count = command_fields(catalog.skills(), change).count();
        let mut commands = Vec::with_capacity(count);
        commands.extend(command_fields(catalog.skills(), change).map(AvailableCommand::from_fields));
        self.turn_ctx.events.prepare_event_reserved(SessionEvent::CommandsChanged { commands }, reservation)
            .map_err(|error| match error {
                SessionSendError::Budget(_) => "content budget exceeded".to_owned(),
                SessionSendError::Closed(_) => "session event channel closed".to_owned(),
            })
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
                let notification = match self.prepare_commands_change(&catalog, None) {
                    Ok(notification) => notification,
                    Err(error) => { let _ = op.respond_to.send(Err(error)); return; }
                };
                self.turn_ctx.extensions.replace_skills(catalog);
                self.turn_ctx
                    .extensions
                    .publish_skills(&self.turn_ctx.bridge);
                let result = notification.send().map_err(|_| "command catalog delivery failed".to_owned());
                let _ = op.respond_to.send(result);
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
        let mut delete_reply = None;
        let mut pending_efforts = Vec::new();
        let mut buffered_notices = Vec::new();

        let (report, bind, origin) = loop {
            tokio::select! {
                finished = &mut work => break finished,
                cmd = self.mailbox.recv(), if !shutting_down => match cmd {
                    Some(SessionCommand::SubmitConfig { change, cancel, respond_to }) => {
                        self.config_queue.push_back(super::config_commit::PendingConfig { change, cancel, reply: respond_to });
                    }
                    Some(SessionCommand::ReadConfig { respond_to }) => { let _ = respond_to.send(self.committed_config()); }

                    None | Some(SessionCommand::Shutdown) => {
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
                    Some(SessionCommand::ForkBarrier { respond_to, .. }) => {let _=respond_to.send(Err("session is busy".into()));}
                Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                        self.answer_snapshot(respond_to);
                    }
                    Some(SessionCommand::MarkSubagentTaint {
                        reason,
                        rollback,
                        preserve,
                        respond_to,
                    }) => {
                        self.answer_mark_subagent_taint(reason, rollback, preserve, respond_to)
                            .await;
                    }
                    Some(SessionCommand::AppendSubagentNotice {
                        notice,
                        before_announce,
                        respond_to,
                    }) => {
                        buffered_notices.push((notice, before_announce, respond_to));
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
                        self.queue_remove(prompt_id);
                    }
                    Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                        self.queue_reorder(prompt_id, delta);
                    }
                    Some(SessionCommand::QueueTake { prompt_id, respond_to }) => {
                        self.queue_take(prompt_id, respond_to);
                    }
                    Some(SessionCommand::QueueBeginEdit { prompt_id }) => {
                        self.queue_begin_edit(prompt_id);
                    }
                    Some(SessionCommand::QueueAbortEdit { drain }) => {
                        self.queue_abort_edit(drain);
                    }
                    Some(SessionCommand::QueueEdit {
                        prompt_id,
                        text,
                        image_spans,
                        drain,
                    }) => {
                        self.queue_edit(prompt_id, text, image_spans, drain);
                    }
                    Some(SessionCommand::QueueSendNow { prompt_id }) => {
                        self.queue_send_now(prompt_id, false);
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
                    Some(SessionCommand::InsertLocal { prompt_id, text, image_spans, client_submission, accepted_to }) => {
                        self.handle_insert_local(prompt_id, text, image_spans, client_submission, accepted_to).await;
                    }
                    Some(SessionCommand::FinishLocal { prompt_id, reply, respond_to }) => {
                        self.finish_local(prompt_id, reply, respond_to);
                    }
                    Some(SessionCommand::ReleaseLocal { prompt_id, start_next }) => {
                        self.release_local(prompt_id, start_next);
                    }
                    Some(SessionCommand::SkillClient { prompt_id, name, args, original_input, image_spans, client_submission, accepted_to, respond_to }) => {
                        self.handle_skill_client(prompt_id, name, args, original_input, image_spans, client_submission, accepted_to, respond_to).await;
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
                        self.handle_prompt(
                            prompt_id,
                            text,
                            image_spans,
                            route,
                            respond_to,
                            accepted_to,
                            client_submission,
                            false,
                        )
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
                            },
                            respond_to,
                            false,
                        );
                    }
                    Some(SessionCommand::Compact { respond_to, .. }) => {
                        let _ = respond_to.send(Err("rewind is already running".into()));
                    }
                    Some(SessionCommand::Rewind { respond_to, .. }) => {
                        let _ = respond_to.send(RewindReport::error("rewind is already running"));
                    }
                    Some(SessionCommand::GetItemsOwned { respond_to }) => {
                        let result = self.turn_ctx.chat.items_owned().await.map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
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
                        self.release_turn(prompt_id);
                    }
                },
            }
        };
        if let Some(bind) = bind {
            self.apply_route_bind(bind, origin);
        }
        for (level, respond_to) in pending_efforts {
            self.apply_set_effort(level, respond_to).await;
        }
        for (notice, before_announce, respond_to) in buffered_notices {
            self.append_subagent_notice(notice, before_announce, respond_to)
                .await;
        }

        let batch = quiet_cancel_batch.unwrap_or_default();
        for ack in cancel_acks {
            let _ = ack.send(batch.clone());
        }
        if shutting_down {
            if let Some(reply) = delete_reply {
                self.delete_reply = Some(reply);
            }
            self.shutdown_session().await;
            return (true, report);
        }
        if report.message == "rewound" {
            self.refresh_live_epoch().await;
        }
        self.commit_pending_config().await;
        self.maybe_start_next();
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
        let sampling = match ctx.sampler.begin_execution() {
            Ok(sampler::TurnSampling::Native) => None,
            Ok(sampler::TurnSampling::Guarded(permit)) => Some(permit),
            Err(_) => {
                let _ = respond_to.send(Err("authentication required".into()));
                return false;
            }
        };
        let snapshot = ctx.extensions.turn_snapshot(&ctx.bridge);
        let images_omitted_emitted = AtomicBool::new(false);
        let work = compact_chat(
            &ctx,
            &cancel,
            focus.as_deref(),
            &snapshot.tools,
            &snapshot.extension_context,
            &images_omitted_emitted,
            sampling.as_ref(),
        );
        tokio::pin!(work);
        let mut cancel_acks = Vec::new();
        let mut quiet_cancel_batch: Option<Vec<RestoredQueueItem>> = None;
        let mut shutting_down = false;
        let mut delete_reply = None;

        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                cmd = self.mailbox.recv(), if !shutting_down => match cmd {
                    Some(SessionCommand::SubmitConfig { change, cancel, respond_to }) => {
                        self.config_queue.push_back(super::config_commit::PendingConfig { change, cancel, reply: respond_to });
                    }
                    Some(SessionCommand::ReadConfig { respond_to }) => { let _ = respond_to.send(self.committed_config()); }

                    None | Some(SessionCommand::Shutdown) => {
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
                    Some(SessionCommand::ForkBarrier { respond_to, .. }) => {let _=respond_to.send(Err("session is busy".into()));}
                    Some(SessionCommand::SnapshotForSubagent { respond_to }) => {
                        self.answer_snapshot(respond_to);
                    }
                    Some(SessionCommand::MarkSubagentTaint {
                        reason,
                        rollback,
                        preserve,
                        respond_to,
                    }) => {
                        self.answer_mark_subagent_taint(reason, rollback, preserve, respond_to)
                            .await;
                    }
                    Some(SessionCommand::AppendSubagentNotice {
                        notice,
                        before_announce,
                        respond_to,
                    }) => {
                        self.append_subagent_notice(notice, before_announce, respond_to)
                            .await;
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
                        self.queue_remove(prompt_id);
                    }
                    Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                        self.queue_reorder(prompt_id, delta);
                    }
                    Some(SessionCommand::QueueTake { prompt_id, respond_to }) => {
                        self.queue_take(prompt_id, respond_to);
                    }
                    Some(SessionCommand::QueueBeginEdit { prompt_id }) => {
                        self.queue_begin_edit(prompt_id);
                    }
                    Some(SessionCommand::QueueAbortEdit { drain }) => {
                        self.queue_abort_edit(drain);
                    }
                    Some(SessionCommand::QueueEdit {
                        prompt_id,
                        text,
                        image_spans,
                        drain,
                    }) => {
                        self.queue_edit(prompt_id, text, image_spans, drain);
                    }
                    Some(SessionCommand::QueueSendNow { prompt_id }) => {
                        self.queue_send_now(prompt_id, false);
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
                    Some(SessionCommand::InsertLocal { prompt_id, text, image_spans, client_submission, accepted_to }) => {
                        self.handle_insert_local(prompt_id, text, image_spans, client_submission, accepted_to).await;
                    }
                    Some(SessionCommand::FinishLocal { prompt_id, reply, respond_to }) => {
                        self.finish_local(prompt_id, reply, respond_to);
                    }
                    Some(SessionCommand::ReleaseLocal { prompt_id, start_next }) => {
                        self.release_local(prompt_id, start_next);
                    }
                    Some(SessionCommand::SkillClient { prompt_id, name, args, original_input, image_spans, client_submission, accepted_to, respond_to }) => {
                        self.handle_skill_client(prompt_id, name, args, original_input, image_spans, client_submission, accepted_to, respond_to).await;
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
                        self.handle_prompt(
                            prompt_id,
                            text,
                            image_spans,
                            route,
                            respond_to,
                            accepted_to,
                            client_submission,
                            false,
                        )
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
                            },
                            respond_to,
                            false,
                        );
                    }
                    Some(SessionCommand::Compact { focus: _, respond_to }) => {
                        let _ = respond_to.send(Err("compact is already running".into()));
                    }
                    Some(SessionCommand::Rewind { respond_to, .. }) => {
                        let _ = respond_to.send(RewindReport::error("compact is already running"));
                    }
                    Some(SessionCommand::GetItemsOwned { respond_to }) => {
                        let result = self.turn_ctx.chat.items_owned().await.map_err(|err| err.to_string());
                        let _ = respond_to.send(result);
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
                        self.release_turn(prompt_id);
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
            Ok(CompactOutcome::Unconfirmed {
                id,
                message,
                terminal_undelivered,
                ..
            }) => Err(format_unconfirmed(id, message, terminal_undelivered)),
            Err(error) => Err(error.to_string()),
        };
        let _ = respond_to.send(command_result);
        let batch = quiet_cancel_batch.unwrap_or_default();
        for ack in cancel_acks {
            let _ = ack.send(batch.clone());
        }

        if shutting_down {
            if let Some(reply) = delete_reply {
                self.delete_reply = Some(reply);
            }
            self.shutdown_session().await;
            return true;
        }
        self.commit_pending_config().await;
        self.maybe_start_next();
        self.publish_queue_state();
        false
    }

    pub(crate) async fn run(mut self) {
        if let Some(path) = self.turn_ctx.chat.persistent_path() {
            match tokio::fs::read(super::config_commit::sidecar(&path)).await {
                Ok(bytes) => {
                    match serde_json::from_slice::<super::config_commit::StoredConfig>(&bytes) {
                        Ok(config) => {
                            self.turn_ctx
                                .permission
                                .set_bypass(config.mode == super::PermissionMode::Bypass);
                            self.turn_ctx.permission.set_accept_edits(
                                config.mode == super::PermissionMode::AcceptEdits,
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
        // Resume restores the ledger from sidecar; header/status only paint after Usage.
        self.turn_ctx.emit_usage().await;
        let mut windows = self.turn_ctx.sampler.model_windows();
        windows.borrow_and_update();
        self.note_runtime_windows();
        let mut windows_open = true;
        let mut stop = false;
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
                    changed = windows.changed(), if windows_open => {
                        match changed {
                            Ok(()) => self.note_windows_and_usage().await,
                            Err(_) => windows_open = false,
                        }
                        continue;
                    }
                }
            };
            match cmd {
                None => {
                    self.shutdown_session().await;
                    stop = true;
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
                    self.release_local(prompt_id, start_next);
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
                    self.handle_skill_client(
                        prompt_id,
                        name,
                        args,
                        original_input,
                        image_spans,
                        client_submission,
                        accepted_to,
                        respond_to,
                    )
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
                    self.handle_prompt(
                        prompt_id,
                        text,
                        image_spans,
                        route,
                        respond_to,
                        accepted_to,
                        client_submission,
                        true,
                    )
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
                    let request = TurnRequest::Skill {
                        name,
                        args,
                        original_input,
                        image_spans,
                    };
                    self.accept_skill_prompt(prompt_id, request, respond_to, true);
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
                        self.waiting_user = waiting_user_pending(&self.turn_ctx.chat.path());
                        let _ = std::fs::remove_file(waiting_path(&self.turn_ctx.chat.path()));
                        self.turn_ctx.emit_usage().await;
                        self.turn_ctx.compact.clear_sticky();
                    }
                    drop(guard);
                    let _ = respond_to.send(report);
                    if stop_after {
                        stop = true;
                    }
                }
                Some(SessionCommand::GetItemsOwned { respond_to }) => {
                    let result = self.turn_ctx.chat.items_owned().await.map_err(|err| err.to_string());
                    let _ = respond_to.send(result);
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
                    self.queue_remove(prompt_id);
                }
                Some(SessionCommand::QueueReorder { prompt_id, delta }) => {
                    self.queue_reorder(prompt_id, delta);
                }
                Some(SessionCommand::QueueTake {
                    prompt_id,
                    respond_to,
                }) => {
                    self.queue_take(prompt_id, respond_to);
                }
                Some(SessionCommand::QueueBeginEdit { prompt_id }) => {
                    self.queue_begin_edit(prompt_id);
                }
                Some(SessionCommand::QueueAbortEdit { drain }) => {
                    self.queue_abort_edit(drain);
                }
                Some(SessionCommand::QueueEdit {
                    prompt_id,
                    text,
                    image_spans,
                    drain,
                }) => {
                    self.queue_edit(prompt_id, text, image_spans, drain);
                }
                Some(SessionCommand::QueueSendNow { prompt_id }) => {
                    self.queue_send_now(prompt_id, true);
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
                    // normalize_skill_name keeps its capacity-sized buffer and
                    // trimmed result alive together before returning.
                    let _normalized_name_owner = match self.turn_ctx.events.reserve_content(0, name.len().saturating_mul(2)) {
                        Ok(owner) => owner,
                        Err(()) => { let _ = respond_to.send(Err("content budget exceeded".into())); continue; }
                    };
                    let normalized_name = skills::normalize_skill_name(&name);
                    let catalog = self.turn_ctx.extensions.skills();
                    let notification = match self.prepare_commands_change(&catalog, Some((&normalized_name, enabled))) {
                        Ok(notification) => notification,
                        Err(error) => { let _ = respond_to.send(Err(error)); continue; }
                    };
                    self.turn_ctx.extensions.set_skill_enabled(&name, enabled);
                    self.turn_ctx
                        .extensions
                        .publish_skills(&self.turn_ctx.bridge);
                    let result = notification.send().map_err(|_| "command catalog delivery failed".to_owned());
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
                Some(SessionCommand::ForkBarrier {
                    mut release,
                    respond_to,
                }) => {
                    if self.running.is_some()
                        || !self.queued.is_empty()
                        || !self.config_queue.is_empty()
                        || self.skills_reload.is_some()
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
                Some(SessionCommand::MarkSubagentTaint {
                    reason,
                    rollback,
                    preserve,
                    respond_to,
                }) => {
                    self.answer_mark_subagent_taint(reason, rollback, preserve, respond_to)
                        .await;
                }
                Some(SessionCommand::AppendSubagentNotice {
                    notice,
                    before_announce,
                    respond_to,
                }) => {
                    self.append_subagent_notice(notice, before_announce, respond_to)
                        .await;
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
                Some(SessionCommand::Shutdown) => {
                    if self.begin_shutdown_or_delete(None).await {
                        stop = true;
                    }
                }
                Some(SessionCommand::ReleaseTurn { prompt_id }) => {
                    self.release_turn(prompt_id);
                }
            }
        }
    }
}

fn waiting_path(session_file: &std::path::Path) -> std::path::PathBuf {
    session_file
        .parent()
        .unwrap_or(session_file)
        .join("waiting-user.json")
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

impl SessionActor {
    async fn consume_waiting_question(&mut self) -> bool {
        let Ok(mut items) = self.turn_ctx.chat.items().await else {
            return false;
        };
        let mut changed = false;
        for item in &mut items {
            if let protocol::ConversationItem::ToolResult(result) = item {
                if let Some(control) = result.control.as_mut() {
                    if !control.consumed {
                        control.consumed = true;
                        changed = true;
                    }
                }
            }
        }
        if changed && self.turn_ctx.chat.replace_items(items).await.is_err() {
            return false;
        }
        let _ = mark_sidecar_consumed(&self.turn_ctx.chat.path());
        self.waiting_user = false;
        true
    }
}

fn write_waiting_mirror(
    session_file: &std::path::Path,
    question_id: &str,
    message: &str,
) -> std::io::Result<()> {
    let path = waiting_path(session_file);
    let body = serde_json::json!({
        "version": 1,
        "question_id": question_id,
        "message": message,
        "consumed": false,
    });
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body.to_string())?;
    std::fs::rename(&tmp, &path)
}

fn mark_sidecar_consumed(session_file: &std::path::Path) -> std::io::Result<()> {
    let path = waiting_path(session_file);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return std::fs::remove_file(&path);
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("consumed".into(), serde_json::Value::Bool(true));
        return std::fs::write(&path, value.to_string());
    }
    std::fs::remove_file(&path)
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

fn stop_cause_from_outcome(outcome: &TurnOutcome) -> StopCause {
    match outcome {
        TurnOutcome::Completed { .. } | TurnOutcome::Empty | TurnOutcome::Steered { .. } => {
            StopCause::Normal
        }
        TurnOutcome::Cancelled => StopCause::Cancel,
        TurnOutcome::Error { .. } => StopCause::Error,
        TurnOutcome::StationarityEnded => StopCause::Stationarity,
        TurnOutcome::MaxTurnsReached { .. } => StopCause::RequestLimit,
        TurnOutcome::WaitingUser { .. } => StopCause::Normal,
        TurnOutcome::RejectedInteraction { .. } => StopCause::Error,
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

fn queued_text(prompt: &QueuedPrompt) -> String {
    match &prompt.request {
        TurnRequest::Prompt { text, .. } => text.clone(),
        TurnRequest::Skill { original_input, .. } => original_input.clone(),
    }
}

fn queued_image_spans(prompt: &QueuedPrompt) -> Vec<ImageSpan> {
    match &prompt.request {
        TurnRequest::Prompt { image_spans, .. } => image_spans.clone(),
        TurnRequest::Skill { image_spans, .. } => image_spans.clone(),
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

fn deferred_queue_id(id: &str) -> String {
    let mut value = String::with_capacity(id.len() + "-run".len());
    value.push_str(id);
    value.push_str("-run");
    value
}
fn queue_request_parts(request: &TurnRequest) -> (&str, &[ImageSpan]) {
    match request {
        TurnRequest::Prompt { text, image_spans } => (text, image_spans),
        TurnRequest::Skill { original_input, image_spans, .. } => (original_input, image_spans),
    }
}
fn queue_row_bytes(id: &str, request: &TurnRequest) -> usize {
    let (text, images) = queue_request_parts(request);
    std::mem::size_of::<QueuedPromptView>() + id.len() + text.len() + preview_line(text, 80).len()
        + images.iter().map(|image| std::mem::size_of::<ImageSpan>() + image.id.len() + image.placeholder.len() + match &image.image {
            protocol::ImageRef::Path { path } => path.len(), protocol::ImageRef::Url { url } => url.len(),
        }).sum::<usize>()
}
fn queue_request_view(id: &str, request: &TurnRequest, inject: bool, leased: bool) -> QueuedPromptView {
    let (text, images) = queue_request_parts(request);
    QueuedPromptView { prompt_id: id.to_owned(), preview: first_line_truncated(text, 80), text: text.to_owned(), image_spans: images.to_vec(),
        kind: if matches!(request, TurnRequest::Prompt { .. }) { QueuedKind::Prompt } else { QueuedKind::Skill }, inject, leased }
}
fn queued_prompt_view(prompt: &QueuedPrompt) -> QueuedPromptView {
    queue_request_view(&prompt.prompt_id, &prompt.request, prompt.inject_target.is_some(), prompt.lease_id.is_some())
}
fn preview_line(text: &str, max_chars: usize) -> &str {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("");
    let end = line.char_indices().nth(max_chars).map_or(line.len(), |(index, _)| index);
    &line[..end]
}
fn first_line_truncated(text: &str, max_chars: usize) -> String {
    preview_line(text, max_chars).to_owned()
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
                client_submission: None,
                accepted_to: None,
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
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
                client_submission: None,
                accepted_to: None,
                persisted_prompt_index: None,
                local_only: false,
                release_to_turn: false,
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
}
