use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicU8;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use sampler::SamplerConfig;
use shell::{SessionEvent, SessionEventReceiver, SessionHandle, SessionWiring};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::config::{
    read_startup_model, FollowUpBehavior, ProviderCatalog, RunEditCards, ShowTimestamps,
    ThemePreference, WorktreeConfig, DEFAULT_MODEL,
};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::termination::TerminationSignals;
use crate::tui::ToastKind;
use crate::tui::{skill_slash_entries, NullView, SessionView, SystemKind};
use crate::ui::{
    InputEvent, InputEventReceiver, OverlayCommand, OverlayKind, PromptQueueView,
    SESSION_INPUT_CHANNEL_CAPACITY,
};

use super::commands::send_prompt;
use super::overlay_build::{
    current_only_catalog, ephemeral_info, finish_route_receipt, finish_skills_reload,
    mcp_tools_map, model_notice, notify_user, refresh_mcps_overlay, session_operation_error,
    show_rewind_report, sync_changes_parent_name, sync_changes_parent_name_for_prompt_started,
    sync_changes_parent_name_from_items, sync_skills_cache_and_view, SkillReloadContext,
};
use super::rail_tasks::RailTaskRefresh;
use super::runtime::{
    publish_model_footer, AfterCancel, ResumeScanWorker, RouteHealthCheck, RouteMemory,
    RouteReceipt, SessionRuntime, StatusSnapshot, ROUTE_INPUT_QUEUE_CAPACITY,
};
use super::runtime::{RewindOperation, RewindUpdate};
use super::session_ops::{
    apply_after_cancel, apply_restore_rows, cancel_all_question_asks, cancellable_busy,
    clear_replace_ui, current_agent_should_drop_permissions, delete_pending,
    derive_auto_fork_title, dismiss_delete_overlay, drop_agent_permission_asks_for_session,
    finish_session_loop, format_retained_worktree_error, handle_exit_with_warnings,
    host_session_factory, install_prepared_session, maybe_enter_creating_from_cancel,
    maybe_enter_creating_from_waiting, queue_permission_ask, queue_question_ask,
    remember_exit_after_cancel, settle_idle_permissions, settle_idle_questions,
    shutdown_exit_with_warnings, take_turn_ended_restore, PostReplaceAction, SessionFactory,
    SessionReplacePhase, TurnEndedRestore,
};
use super::TerminalEvents;

async fn refresh_route_chrome(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    rt.sync_status_from_committed().await;
    rt.status.effort_auto = rt.handle.effort_auto();
    publish_model_footer(view, &rt.status, &rt.catalog);
    view.set_context_window(rt.status.context_window);
}

fn publish_running_tasks(
    view: &mut dyn SessionView,
    handle: &SessionHandle,
    rail_tasks: &mut RailTaskRefresh,
) {
    let tasks = handle.running_tasks();
    rail_tasks.observe_running(&tasks);
    view.set_running_tasks(&tasks);
}

fn route_input_receiver_ready(rt: &SessionRuntime) -> bool {
    rt.route_receipt.is_none() || rt.route_input_queue.len() < ROUTE_INPUT_QUEUE_CAPACITY
}

enum RouteUpdate {
    Receipt(Result<Result<shell::RouteChange, String>, tokio::sync::oneshot::error::RecvError>),
    Health(Option<bool>),
}

async fn finish_route_switch(
    rt: &mut SessionRuntime,
    update: RouteUpdate,
    view: &mut dyn SessionView,
) -> Option<i32> {
    let mut pending = rt.route_receipt.take()?;
    let current = pending.session_id == rt.handle.session_id()
        && pending.request_sequence == rt.route_request_sequence;
    if !current || rt.replace_phase.is_some() {
        rt.reject_route_inputs(view, "Queued input rejected because the session changed");
        rt.replaying_route_inputs = false;
        rt.route_input_replay_cancelled = false;
        if !matches!(rt.replace_phase, Some(SessionReplacePhase::Creating { .. })) {
            view.set_ui_operation(None);
        }
        return None;
    }

    let (res, blocked) = match update {
        RouteUpdate::Receipt(Ok(Err(failure)))
            if failure != "cancelled"
                && !rt.route_input_replay_cancelled
                && !rt.route_input_queue.is_empty() =>
        {
            // The failure alone cannot distinguish rollback from blocked sampling.
            // Keep the route busy while the event loop services controls.
            let rx = rt.handle.sampling_blocked();
            pending.health = Some(RouteHealthCheck { failure, rx });
            rt.route_receipt = Some(pending);
            return None;
        }
        RouteUpdate::Receipt(res) => (res, None),
        RouteUpdate::Health(blocked) => {
            let health = pending
                .health
                .take()
                .expect("health update requires a pending check");
            (Ok(Err(health.failure)), blocked)
        }
    };
    let changed = matches!(res, Ok(Ok(shell::RouteChange::Changed)));
    let (committed, config_error) = if changed {
        match rt.handle.config_snapshot().await {
            Ok(snapshot) => (Some(snapshot), None),
            Err(err) => (None, Some(err)),
        }
    } else {
        (None, None)
    };
    // Unchanged already certifies an unblocked route.
    let rejection = match &res {
        _ if rt.route_input_queue.is_empty() => None,
        _ if rt.route_input_replay_cancelled => Some("Queued input cancelled during model switch"),
        Ok(Ok(_)) if config_error.is_none() => None,
        Ok(Err(error)) if error == "cancelled" => {
            Some("Queued input cancelled during model switch")
        }
        Ok(Err(_)) => match blocked {
            Some(false) => None,
            Some(true) => Some("Queued input rejected because sampling is blocked"),
            None => Some("Queued input rejected because the model route is unconfirmed"),
        },
        Err(_) | Ok(Ok(_)) => Some("Queued input rejected because the model route is unconfirmed"),
    };
    // Only apply the selection from the same config snapshot after this
    // session's main route has been confirmed, before replaying queued input.
    let mut small_error = None;
    if matches!(res, Ok(Ok(_))) && config_error.is_none() {
        if let Some(next) = pending.reload_small_model.take() {
            if !matches!(
                (&rt.status.small_model, next.as_ref()),
                (
                    shell::SmallModelRoute::Unconfigured,
                    shell::SmallModelRoute::Unconfigured
                )
            ) {
                match rt.handle.set_small_model((*next).clone()).await {
                    Ok(()) => {
                        rt.route_memory.set_small_model((*next).clone());
                        rt.status.small_model = *next;
                    }
                    Err(err) => {
                        pending.reload_summary = None;
                        small_error = Some(err);
                    }
                }
            }
        }
    }
    finish_route_receipt(
        pending,
        res,
        &rt.catalog,
        &rt.route_memory,
        &mut rt.status,
        &mut rt.images_omitted_noted,
        view,
        committed.as_ref(),
        config_error.as_deref(),
    );
    if let Some(err) = small_error {
        session_operation_error(
            view,
            &format!("Could not reload the small model: {err}. Retry /reload."),
        );
    }
    if changed {
        let effort_auto = rt.handle.effort_auto();
        if rt.status.effort_auto != effort_auto {
            rt.status.effort_auto = effort_auto;
            publish_model_footer(view, &rt.status, &rt.catalog);
        }
    }
    rt.route_input_replay_cancelled = false;
    if let Some(reason) = rejection {
        rt.reject_route_inputs(view, reason);
        return None;
    }

    // Stop at the next switch. Its receipt owns the untouched FIFO suffix.
    rt.replaying_route_inputs = true;
    while rt.route_receipt.is_none() {
        let Some(input) = rt.route_input_queue.pop_front() else {
            break;
        };
        if let Some(code) = rt.dispatch_input(input, view).await {
            rt.replaying_route_inputs = false;
            return Some(code);
        }
    }
    rt.replaying_route_inputs = false;
    None
}

fn publish_bound_changes(
    view: &mut dyn SessionView,
    handle: &SessionHandle,
    changes_rx: &mut tokio::sync::watch::Receiver<tools::TurnDiffSnapshot>,
) {
    view.bind_changes(&handle.session_id());
    view.set_changes(&changes_rx.borrow_and_update());
}

fn clear_unconfirmed_on_ack(queue: &mut PromptQueueView, view: &mut dyn SessionView, clear: bool) {
    if !clear {
        return;
    }
    queue.clear_unconfirmed();
    view.set_queue(queue);
}

fn maybe_clear_idle_cancelling(rt: &SessionRuntime, view: &mut dyn SessionView) {
    if rt.cancel_wait.is_none()
        && rt.replace_phase.is_none()
        && rt.queue.running_prompt_id.is_none()
        && rt.compact_rx.is_none()
        && rt.route_receipt.is_none()
        && rt.mcp_rx.is_none()
        && rt.skills_rx.is_none()
        && rt.reload_rx.is_none()
    {
        view.clear_cancelling();
    }
}

/// Runs a session with a caller-provided input channel. Capture permission answers
/// with [`InteractivePermission::capture_line`] before sending them on the channel.
#[allow(clippy::too_many_arguments)]
pub async fn run_session_loop(
    handle: SessionHandle,
    events: SessionEventReceiver,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    input_rx: InputEventReceiver,
    first_prompt: Option<String>,
    sampler: SamplerConfig,
    wiring: SessionWiring,
) -> i32 {
    let live_auto_compact_threshold =
        Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let mut wiring = wiring;
    let route_memory = RouteMemory::install(&mut wiring, &sampler);
    let factory = host_session_factory(
        handle.cwd(),
        route_memory.clone(),
        permission.clone(),
        None,
        wiring.clone(),
        live_auto_compact_threshold.clone(),
        Vec::new(),
    );
    let mut view = NullView::default();
    run_session_loop_with_max_turns(
        handle,
        events,
        permission,
        asks_rx,
        Some(input_rx),
        None,
        first_prompt,
        sampler,
        None,
        factory,
        None,
        FollowUpBehavior::default(),
        wiring.extensions().skill_user_dir.clone(),
        wiring.extensions().skill_home.clone(),
        live_auto_compact_threshold,
        ThemePreference::Oscura,
        RunEditCards::Expanded,
        ShowTimestamps::On,
        route_memory,
        None,
        None,
        WorktreeConfig::default(),
        Vec::new(),
        &mut view,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session_loop_with_factory<V: SessionView + TerminalEvents>(
    handle: SessionHandle,
    events: SessionEventReceiver,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    input_rx: InputEventReceiver,
    term_rx: Option<TerminalEventReceiver>,
    first_prompt: Option<String>,
    sampler: SamplerConfig,
    wiring: SessionWiring,
    factory: SessionFactory,
    view: &mut V,
) -> i32 {
    let live_auto_compact_threshold =
        Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let route_memory = RouteMemory::from_wiring(&wiring, &sampler);
    run_session_loop_with_max_turns(
        handle,
        events,
        permission,
        asks_rx,
        Some(input_rx),
        term_rx,
        first_prompt,
        sampler,
        None,
        factory,
        None,
        FollowUpBehavior::default(),
        wiring.extensions().skill_user_dir.clone(),
        wiring.extensions().skill_home.clone(),
        live_auto_compact_threshold,
        ThemePreference::Oscura,
        RunEditCards::Expanded,
        ShowTimestamps::On,
        route_memory,
        None,
        None,
        WorktreeConfig::default(),
        Vec::new(),
        view,
    )
    .await
}

#[derive(Clone, Copy)]
struct BoundPermissionKey {
    prompt_id: uuid::Uuid,
    pressed_at: Instant,
    last_seen: Instant,
}

#[derive(Debug)]
pub(crate) struct CapturedTerminalEvent {
    pub(crate) event: Event,
    pub(crate) prompt_id: Option<uuid::Uuid>,
    blocked_prompt: Option<uuid::Uuid>,
    // The start of a legacy press burst can precede this event's capture time.
    held_since: Option<Instant>,
    captured_at: Instant,
}

// One bounded FIFO covers the session lane and one extra burst from the
// physical reader. Paste buffers also have a shared allocation budget.
const TERMINAL_EVENT_CAPACITY: usize = 2 * SESSION_INPUT_CHANNEL_CAPACITY;
const TERMINAL_PASTE_BYTES: usize = 4 * 1024 * 1024;
const TERMINAL_EVENT_CONTROL_CAPACITY: usize = 8;
const TERMINAL_OVERLOAD: &str =
    "Terminal input limit exceeded. Some input was rejected. Check your draft before submitting.";

const TERMINAL_SUBMIT_HELD: &str =
    "Input lost. Review your draft, then press Right Arrow to unlock submission.";

struct NormalTerminalEvent {
    captured: CapturedTerminalEvent,
    _paste_bytes: Option<OwnedSemaphorePermit>,
    hold_submission: bool,
}

#[derive(Clone)]
pub(crate) struct TerminalEventSender {
    normal: mpsc::Sender<NormalTerminalEvent>,
    paste_bytes: Arc<Semaphore>,
    control: mpsc::Sender<CapturedTerminalEvent>,
    overload: mpsc::Sender<()>,
}

pub(crate) struct TerminalEventReceiver {
    normal: mpsc::Receiver<NormalTerminalEvent>,
    control: mpsc::Receiver<CapturedTerminalEvent>,
    overload: mpsc::Receiver<()>,
}

fn terminal_event_is_control(event: &Event) -> bool {
    match event {
        Event::Resize(..) => true,
        Event::Key(key) => {
            key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D'))
        }
        _ => false,
    }
}

pub(crate) fn terminal_event_channel() -> (TerminalEventSender, TerminalEventReceiver) {
    let (normal, normal_rx) = mpsc::channel(TERMINAL_EVENT_CAPACITY);
    let (control, control_rx) = mpsc::channel(TERMINAL_EVENT_CONTROL_CAPACITY);
    let (overload, overload_rx) = mpsc::channel(1);
    (
        TerminalEventSender {
            normal,
            paste_bytes: Arc::new(Semaphore::new(TERMINAL_PASTE_BYTES)),
            control,
            overload,
        },
        TerminalEventReceiver {
            normal: normal_rx,
            control: control_rx,
            overload: overload_rx,
        },
    )
}

impl TerminalEventSender {
    fn try_send_normal(
        &self,
        captured: CapturedTerminalEvent,
        hold_submission: bool,
    ) -> Result<(), CapturedTerminalEvent> {
        let permit = if let Event::Paste(text) = &captured.event {
            let Ok(bytes) = u32::try_from(text.capacity()) else {
                return Err(captured);
            };
            let Ok(permit) = Arc::clone(&self.paste_bytes).try_acquire_many_owned(bytes) else {
                return Err(captured);
            };
            Some(permit)
        } else {
            None
        };
        self.normal
            .try_send(NormalTerminalEvent {
                captured,
                _paste_bytes: permit,
                hold_submission,
            })
            .map_err(|error| error.into_inner().captured)
    }

    #[cfg(test)]
    pub(crate) fn send(&self, event: CapturedTerminalEvent) -> Result<(), CapturedTerminalEvent> {
        if terminal_event_is_control(&event.event) {
            self.control
                .try_send(event)
                .map_err(|error| error.into_inner())
        } else {
            self.try_send_normal(event, false)
        }
    }
}

impl TerminalEventReceiver {
    async fn recv(
        &mut self,
        normal_ready: bool,
    ) -> Option<Result<CapturedTerminalEvent, &'static str>> {
        tokio::select! {
            biased;
            Some(event) = self.control.recv() => Some(Ok(event)),
            // Drain accepted input first when possible. A pending overload
            // pauses normal admission, so this cannot starve the warning.
            Some(event) = self.normal.recv(), if normal_ready => {
                // Intercept before the composer can consume the draft.
                if event.hold_submission {
                    Some(Err(TERMINAL_SUBMIT_HELD))
                } else {
                    Some(Ok(event.captured))
                }
            },
            Some(()) = self.overload.recv() => Some(Err(TERMINAL_OVERLOAD)),
            else => {
                if !normal_ready && !self.normal.is_empty() {
                    // The reader closed with accepted input still awaiting a route receipt.
                    std::future::pending().await
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct TerminalEventCapture {
    keys: HashMap<KeyCode, BoundPermissionKey>,
    blocked: Option<(uuid::Uuid, KeyCode)>,
}

impl TerminalEventCapture {
    #[cfg(test)]
    pub(crate) fn capture(
        &mut self,
        event: Event,
        prompt_id: Option<uuid::Uuid>,
    ) -> CapturedTerminalEvent {
        self.capture_with_guidance(event, prompt_id, false)
    }

    #[cfg(test)]
    pub(crate) fn capture_at(
        &mut self,
        event: Event,
        prompt_id: Option<uuid::Uuid>,
        now: Instant,
    ) -> CapturedTerminalEvent {
        self.capture_with_guidance_at(event, prompt_id, false, now)
    }

    pub(crate) fn capture_with_guidance(
        &mut self,
        event: Event,
        prompt_id: Option<uuid::Uuid>,
        guidance_active: bool,
    ) -> CapturedTerminalEvent {
        self.capture_with_guidance_at(event, prompt_id, guidance_active, Instant::now())
    }

    pub(crate) fn capture_with_guidance_at(
        &mut self,
        event: Event,
        mut prompt_id: Option<uuid::Uuid>,
        guidance_active: bool,
        now: Instant,
    ) -> CapturedTerminalEvent {
        let mut blocked_prompt = None;
        let mut held_since = None;
        if let Event::Key(key) = &event {
            let code = match key.code {
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::CONTROL) => KeyCode::Enter,
                KeyCode::Esc => key.code,
                KeyCode::Tab | KeyCode::F(6) if key.modifiers.is_empty() => key.code,
                KeyCode::Char(ch @ ('1'..='9' | 'y' | 'Y' | 'a' | 'A' | 'c' | 'C' | 'n' | 'N'))
                    if !key.modifiers.intersects(
                        KeyModifiers::CONTROL
                            | KeyModifiers::ALT
                            | KeyModifiers::SUPER
                            | KeyModifiers::META,
                    ) =>
                {
                    KeyCode::Char(ch.to_ascii_lowercase())
                }
                _ => {
                    return CapturedTerminalEvent {
                        event,
                        prompt_id,
                        blocked_prompt,
                        held_since,
                        captured_at: now,
                    };
                }
            };
            match key.kind {
                KeyEventKind::Press
                    if guidance_active
                        && prompt_id.is_some()
                        && !matches!(code, KeyCode::Tab | KeyCode::F(6)) => {}
                KeyEventKind::Repeat
                    if guidance_active
                        && prompt_id.is_some()
                        && matches!(code, KeyCode::Char(_)) => {}
                KeyEventKind::Press if code == KeyCode::Tab && key.modifiers.is_empty() => {
                    // Legacy terminals cannot distinguish a fresh press from a held
                    // shortcut. Tab can re-enable the blocked key for this card.
                    if let Some((blocked_prompt, blocked_key)) = self.blocked {
                        if prompt_id == Some(blocked_prompt) {
                            self.keys.remove(&blocked_key);
                            self.blocked = None;
                        }
                    }
                }
                KeyEventKind::Press => {
                    // Legacy terminals (and Kitty without flag 8) do not report Release
                    // for plain shortcuts, so a held key arrives as repeated Press. Keep
                    // the binding while presses keep arriving within the repeat window,
                    // and unlock once the key has been idle past the repeat window.
                    if let Some(current) = prompt_id {
                        match self.keys.get_mut(&code) {
                            Some(entry) => {
                                if now.saturating_duration_since(entry.last_seen)
                                    >= crate::ui::LEGACY_KEY_IDLE_UNLOCK
                                {
                                    entry.prompt_id = current;
                                    entry.pressed_at = now;
                                    if self.blocked == Some((current, code)) {
                                        self.blocked = None;
                                    }
                                } else if entry.prompt_id != current {
                                    self.blocked = Some((current, code));
                                    blocked_prompt = Some(current);
                                } else {
                                    held_since = Some(entry.pressed_at);
                                }
                                entry.last_seen = now;
                                prompt_id = Some(entry.prompt_id);
                            }
                            None => {
                                self.keys.insert(
                                    code,
                                    BoundPermissionKey {
                                        prompt_id: current,
                                        pressed_at: now,
                                        last_seen: now,
                                    },
                                );
                                prompt_id = Some(current);
                            }
                        }
                    }
                }
                KeyEventKind::Repeat => {
                    prompt_id = self.keys.get_mut(&code).map(|entry| {
                        held_since = Some(entry.pressed_at);
                        entry.last_seen = now;
                        entry.prompt_id
                    });
                }
                KeyEventKind::Release => {
                    let released = self.keys.remove(&code).map(|entry| entry.prompt_id);
                    if self.blocked.is_some_and(|(_, blocked)| blocked == code) {
                        self.blocked = None;
                    }
                    if !(guidance_active && prompt_id.is_some()) {
                        prompt_id = released;
                    }
                }
            }
        }
        CapturedTerminalEvent {
            event,
            prompt_id,
            blocked_prompt,
            held_since,
            captured_at: now,
        }
    }
}

impl CapturedTerminalEvent {
    pub(crate) fn route<V: SessionView + TerminalEvents>(
        self,
        rt: &SessionRuntime,
        view: &mut V,
    ) -> Option<InputEvent> {
        if matches!(
            self.event,
            Event::Key(_) | Event::Mouse(_) | Event::Paste(_)
        ) {
            let active = rt.active_ask.as_ref().map(|ask| ask.prompt_id);
            let presented = rt.permission.presented_prompt();
            if self.prompt_id != active
                || self.prompt_id != presented
                || rt
                    .active_ask
                    .as_ref()
                    .is_some_and(|ask| ask.reply.is_closed())
            {
                // A zero-sized terminal cannot publish a presented request. Only a
                // fresh interrupt for the same transition may reach this view.
                if presented.is_none()
                    && rt.active_ask.as_ref().is_some_and(|ask| {
                        !ask.reply.is_closed()
                            && self.prompt_id.is_none_or(|id| id == ask.prompt_id)
                            && view.can_interrupt_transition(
                                ask.prompt_id,
                                &self.event,
                                self.captured_at,
                            )
                    })
                {
                    return view.handle_terminal_at(self.event, self.captured_at);
                }
                // Never rebind a decision, a held shortcut, or input from a previous
                // prompt. Only unbound edits may finish in an interrupted editor.
                if let (None, Some(id), None) = (self.prompt_id, active, self.blocked_prompt) {
                    let edit = match &self.event {
                        Event::Paste(_) => true,
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            matches!(
                                key.code,
                                KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                            ) && (key.modifiers - KeyModifiers::SHIFT).is_empty()
                        }
                        _ => false,
                    };
                    if edit {
                        view.edit_before_approval(&self.event, id);
                    }
                }
                if matches!(
                    self.event,
                    Event::Mouse(MouseEvent {
                        kind: MouseEventKind::Up(MouseButton::Left),
                        ..
                    })
                ) {
                    view.clear_stale_left_release();
                }
                if let Some(id) =
                    active.filter(|_| active == self.blocked_prompt && active == presented)
                {
                    view.permission_shortcut_blocked(id);
                }
                return None;
            }
        }
        // An F6 switch keeps the same prompt ID. A held shortcut can arrive
        // after repaint even when its initial press was rejected as stale.
        if self
            .held_since
            .is_some_and(|at| view.stale_permission_hold(at))
        {
            if let Some(id) = self.prompt_id {
                view.permission_shortcut_held(id);
            }
            return None;
        }
        // Check F6 against the new entry using the start of the burst,
        // even when the conversation and prompt have not changed.
        let captured_at = match &self.event {
            Event::Key(key) if key.code == KeyCode::F(6) => {
                self.held_since.unwrap_or(self.captured_at)
            }
            _ => self.captured_at,
        };
        let input = view.handle_terminal_at(self.event, captured_at)?;
        match (self.prompt_id, input) {
            (Some(prompt_id), InputEvent::Line(line)) => {
                Some(InputEvent::PermissionLine { prompt_id, line })
            }
            (Some(captured_id), InputEvent::PermissionAction { prompt_id, action }) => (captured_id
                == prompt_id)
                .then_some(InputEvent::PermissionAction { prompt_id, action }),
            (None, InputEvent::PermissionAction { .. }) => None,
            (_, input) => Some(input),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubmitGuard {
    Ready,
    NeedAcknowledgement,
    AwaitingRightArrow,
}

// Keep this in sync with TuiView::handle_input_key. Shift/Alt+Enter edits
// the draft, while Ctrl+Enter, Ctrl+Q and Ctrl+O submit it.
fn terminal_submit_key(event: &Event) -> Option<KeyEventKind> {
    let Event::Key(key) = event else {
        return None;
    };
    let submits = match key.code {
        KeyCode::Enter => !key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT),
        KeyCode::Char('q' | 'Q' | 'o' | 'O') => key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    };
    submits.then_some(key.kind)
}

/// Routes raw terminal events into the bounded lanes without letting a normal
/// send prevent immediately classifiable control events from being read.
struct TerminalEventProducer {
    tx: TerminalEventSender,
    capture: TerminalEventCapture,
    submit_guard: SubmitGuard,
}

impl TerminalEventProducer {
    fn new(tx: TerminalEventSender) -> Self {
        Self {
            tx,
            capture: TerminalEventCapture::default(),
            submit_guard: SubmitGuard::Ready,
        }
    }

    fn is_closed(&self) -> bool {
        self.tx.normal.is_closed()
    }

    fn push_event(
        &mut self,
        event: Event,
        prompt_id: Option<uuid::Uuid>,
        guidance_active: bool,
    ) -> Result<(), ()> {
        let control = terminal_event_is_control(&event);
        let captured = self
            .capture
            .capture_with_guidance(event, prompt_id, guidance_active);
        if control {
            return self.tx.control.blocking_send(captured).map_err(|_| ());
        }
        // The physical reader cannot wait for normal capacity: the next key
        // may be Ctrl-C. Reject the rest of the burst (including Enter) until
        // the UI sees the warning. Repeated overloads share one pending notice.
        if self.tx.overload.capacity() == 0 {
            return Ok(());
        }
        // A legacy terminal may send an unlimited stream of Press events
        // while Enter is held. Require a distinct acknowledgement key after
        // the first blocked submit. Never rebind older queued input to it.
        if self.submit_guard == SubmitGuard::AwaitingRightArrow
            && matches!(&captured.event, Event::Key(key)
                if key.kind == KeyEventKind::Press && key.code == KeyCode::Right
                    && key.modifiers.is_empty())
        {
            self.submit_guard = SubmitGuard::Ready;
            return Ok(());
        }
        let submit = terminal_submit_key(&captured.event);
        if submit == Some(KeyEventKind::Repeat) && self.submit_guard != SubmitGuard::Ready {
            return Ok(());
        }
        let hold = submit == Some(KeyEventKind::Press) && self.submit_guard != SubmitGuard::Ready;
        if self.tx.try_send_normal(captured, hold).is_err() {
            self.submit_guard = SubmitGuard::NeedAcknowledgement;
            match self.tx.overload.try_send(()) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                Err(mpsc::error::TrySendError::Closed(())) => return Err(()),
            }
        } else if hold {
            self.submit_guard = SubmitGuard::AwaitingRightArrow;
        }
        Ok(())
    }
}

trait TerminalEventSource {
    fn poll(&mut self, timeout: Duration) -> Result<bool, ()>;
    fn read(&mut self) -> Result<Event, ()>;
}

struct CrosstermEventSource;

impl TerminalEventSource for CrosstermEventSource {
    fn poll(&mut self, timeout: Duration) -> Result<bool, ()> {
        event::poll(timeout).map_err(|_| ())
    }

    fn read(&mut self) -> Result<Event, ()> {
        event::read().map_err(|_| ())
    }
}

fn run_crossterm_event_reader<S: TerminalEventSource>(
    host: Arc<InteractivePermission>,
    mut producer: TerminalEventProducer,
    mut source: S,
) {
    let mut prompt_id = None;
    while !producer.is_closed() {
        let presented = host.presented_prompt();
        let timeout = if presented == prompt_id {
            Duration::from_millis(25)
        } else {
            Duration::ZERO
        };
        match source.poll(timeout) {
            Ok(true) => match source.read() {
                Ok(event) => {
                    let guidance_active =
                        prompt_id.is_some() && host.guidance_prompt() == prompt_id;
                    if producer
                        .push_event(event, prompt_id, guidance_active)
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            },
            // Drain already-ready input under its previous ID before arming a frame.
            Ok(false) => prompt_id = presented,
            Err(_) => break,
        }
    }
}

pub(crate) fn spawn_crossterm_events(host: Arc<InteractivePermission>) -> TerminalEventReceiver {
    let (tx, rx) = terminal_event_channel();
    std::thread::spawn(move || {
        run_crossterm_event_reader(host, TerminalEventProducer::new(tx), CrosstermEventSource);
    });
    rx
}

#[cfg(test)]
#[test]
fn crossterm_producer_keeps_control_events_reachable_during_normal_backpressure() {
    use crossterm::event::KeyEvent;

    let (tx, mut rx) = terminal_event_channel();
    let mut producer = TerminalEventProducer::new(tx);

    for index in 0..=SESSION_INPUT_CHANNEL_CAPACITY {
        producer
            .push_event(Event::Paste(format!("ordinary event {index}")), None, false)
            .expect("producer accepts ordinary events without dropping them");
    }

    for event in [
        Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Event::Resize(120, 40),
    ] {
        producer
            .push_event(event, None, false)
            .expect("control event must use the independent lane");
    }

    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    for _ in 0..3 {
        let captured = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(1), rx.recv(false)).await })
            .expect("control event should not wait on normal lane")
            .expect("control lane remains open")
            .expect("within input budget");
        assert!(terminal_event_is_control(&captured.event));
    }

    for index in 0..=SESSION_INPUT_CHANNEL_CAPACITY {
        let captured = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(1), rx.recv(true)).await })
            .expect("ordinary event should remain queued")
            .expect("normal lane remains open")
            .expect("within input budget");
        assert_eq!(
            captured.event,
            Event::Paste(format!("ordinary event {index}"))
        );
    }
    drop(producer);
    drop(rx);
}

#[cfg(test)]
#[test]
fn crossterm_producer_keeps_control_events_reachable_while_normal_send_blocks() {
    use crossterm::event::KeyEvent;
    use std::collections::VecDeque;

    let (tx, mut rx) = terminal_event_channel();

    for index in 0..SESSION_INPUT_CHANNEL_CAPACITY {
        tx.send(
            TerminalEventCapture::default()
                .capture(Event::Paste(format!("already queued event {index}")), None),
        )
        .expect("normal lane should accept its capacity");
    }

    let (permission, _asks) = InteractivePermission::pair();
    let events = VecDeque::from([
        Event::Paste("ordinary event 1 behind the full lane".to_string()),
        Event::Paste("ordinary event 2 behind the full lane".to_string()),
        Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Event::Resize(120, 40),
    ]);
    let reader = std::thread::spawn(move || {
        run_crossterm_event_reader(
            permission,
            TerminalEventProducer::new(tx),
            ScriptedTerminalEventSource { events },
        );
    });

    let runtime = tokio::runtime::Runtime::new().expect("test runtime");
    let controls = runtime.block_on(async {
        let mut controls = Vec::new();
        for _ in 0..3 {
            controls.push(
                tokio::time::timeout(Duration::from_secs(1), rx.recv(false))
                    .await
                    .expect("control event should not wait on normal lane")
                    .expect("control lane remains open")
                    .expect("within input budget")
                    .event,
            );
        }
        controls
    });
    assert_eq!(
        controls,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Event::Resize(120, 40),
        ]
    );

    for index in 0..SESSION_INPUT_CHANNEL_CAPACITY {
        let captured = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(1), rx.recv(true)).await })
            .expect("ordinary event should remain queued")
            .expect("normal lane remains open")
            .expect("within input budget");
        assert_eq!(
            captured.event,
            Event::Paste(format!("already queued event {index}"))
        );
    }
    for index in 1..=2 {
        let captured = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(1), rx.recv(true)).await })
            .expect("ordinary event should be released after normal capacity drains")
            .expect("normal lane remains open")
            .expect("within input budget");
        assert_eq!(
            captured.event,
            Event::Paste(format!("ordinary event {index} behind the full lane"))
        );
    }

    reader.join().expect("physical reader should exit cleanly");
    drop(rx);
}

#[cfg(test)]
#[test]
fn crossterm_full_fifo_reports_overload_and_still_reads_controls() {
    use crossterm::event::KeyEvent;

    let (tx, mut rx) = terminal_event_channel();
    let (permission, _asks) = InteractivePermission::pair();
    let controls = [
        Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Event::Resize(120, 40),
    ];
    let events = (0..TERMINAL_EVENT_CAPACITY * 3)
        .map(|index| Event::Paste(index.to_string()))
        .chain(controls.iter().cloned())
        .collect();
    let (finished, done) = tokio::sync::oneshot::channel();
    let reader = std::thread::spawn(move || {
        run_crossterm_event_reader(
            permission,
            TerminalEventProducer::new(tx),
            ScriptedTerminalEventSource { events },
        );
        let _ = finished.send(());
    });
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        tokio::time::timeout(Duration::from_secs(1), done)
            .await
            .expect("full FIFO must not stop the reader before the controls")
            .unwrap();
        assert_eq!(rx.normal.len(), TERMINAL_EVENT_CAPACITY);
        assert_eq!(rx.control.len(), controls.len());
        assert_eq!(rx.overload.len(), 1);
        for expected in controls {
            assert_eq!(rx.recv(false).await.unwrap().unwrap().event, expected);
        }
        assert_eq!(
            rx.recv(false).await.unwrap().unwrap_err(),
            TERMINAL_OVERLOAD
        );
        for index in 0..TERMINAL_EVENT_CAPACITY {
            let event = rx.recv(true).await.unwrap().unwrap();
            assert_eq!(event.event, Event::Paste(index.to_string()));
        }
        assert!(rx.recv(true).await.is_none());
    });
    reader.join().unwrap();
}

#[cfg(test)]
#[test]
fn crossterm_paste_budget_bounds_retained_bytes_and_recovers_after_drain() {
    use crossterm::event::KeyEvent;

    let (tx, mut rx) = terminal_event_channel();
    let mut producer = TerminalEventProducer::new(tx);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let receive = |rx: &mut TerminalEventReceiver, normal_ready| {
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(1), rx.recv(normal_ready))
                .await
                .expect("terminal delivery timed out")
                .expect("terminal lane closed")
        })
    };
    let half = TERMINAL_PASTE_BYTES / 2;
    for _ in 0..2 {
        producer
            .push_event(Event::Paste("x".repeat(half)), None, false)
            .unwrap();
    }
    producer
        .push_event(Event::Paste("overflow".into()), None, false)
        .unwrap();
    producer
        .push_event(Event::Key(KeyCode::Enter.into()), None, false)
        .unwrap();
    let interrupt = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    producer.push_event(interrupt.clone(), None, false).unwrap();
    assert_eq!(receive(&mut rx, false).unwrap().event, interrupt);
    assert_eq!(receive(&mut rx, false).unwrap_err(), TERMINAL_OVERLOAD);
    assert_eq!(rx.normal.len(), 2);
    for _ in 0..2 {
        assert!(matches!(receive(&mut rx, true).unwrap().event,
            Event::Paste(text) if text.len() == half));
    }

    // Charge spare capacity as well as the visible UTF-8 bytes.
    let oversized = String::with_capacity(TERMINAL_PASTE_BYTES + 1);
    producer
        .push_event(Event::Paste(oversized), None, false)
        .unwrap();
    assert_eq!(receive(&mut rx, false).unwrap_err(), TERMINAL_OVERLOAD);
    producer
        .push_event(Event::Paste("retry".into()), None, false)
        .unwrap();
    drop(producer);
    assert_eq!(
        receive(&mut rx, true).unwrap().event,
        Event::Paste("retry".into())
    );
    assert!(runtime.block_on(rx.recv(true)).is_none());
}

#[cfg(test)]
#[test]
fn crossterm_late_submit_after_overload_requires_a_fresh_confirmation() {
    use crossterm::event::KeyEvent;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    for key in [
        KeyEvent::from(KeyCode::Enter),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    ] {
        let (tx, mut rx) = terminal_event_channel();
        let mut producer = TerminalEventProducer::new(tx);
        let receive = |rx: &mut TerminalEventReceiver, normal_ready| {
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(1), rx.recv(normal_ready))
                    .await
                    .expect("terminal delivery timed out")
                    .expect("terminal lane closed")
            })
        };
        // Deliver the warning before draining older accepted events. An Enter
        // captured before the lost paste cannot acknowledge that loss.
        let enter = Event::Key(KeyCode::Enter.into());
        producer.push_event(enter.clone(), None, false).unwrap();
        producer
            .push_event(Event::Paste("prefix".into()), None, false)
            .unwrap();
        let oversized = String::with_capacity(TERMINAL_PASTE_BYTES + 1);
        producer
            .push_event(Event::Paste(oversized), None, false)
            .unwrap();
        assert_eq!(receive(&mut rx, false).unwrap_err(), TERMINAL_OVERLOAD);
        let interrupt = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        producer.push_event(interrupt.clone(), None, false).unwrap();
        assert_eq!(receive(&mut rx, false).unwrap().event, interrupt);
        producer
            .push_event(Event::Paste("suffix".into()), None, false)
            .unwrap();
        producer.push_event(Event::Key(key), None, false).unwrap();
        let mut repeated = key;
        repeated.kind = KeyEventKind::Repeat;
        producer
            .push_event(Event::Key(repeated), None, false)
            .unwrap();
        assert_eq!(receive(&mut rx, true).unwrap().event, enter);
        for text in ["prefix", "suffix"] {
            assert_eq!(
                receive(&mut rx, true).unwrap().event,
                Event::Paste(text.into())
            );
        }
        assert_eq!(receive(&mut rx, true).unwrap_err(), TERMINAL_SUBMIT_HELD);
        assert!(rx.normal.is_empty());
        // A held key on a legacy terminal reports Press rather than Repeat.
        for _ in 0..3 {
            producer.push_event(Event::Key(key), None, false).unwrap();
            assert_eq!(receive(&mut rx, true).unwrap_err(), TERMINAL_SUBMIT_HELD);
        }
        producer
            .push_event(Event::Key(KeyCode::Right.into()), None, false)
            .unwrap();
        producer.push_event(Event::Key(key), None, false).unwrap();
        assert_eq!(receive(&mut rx, true).unwrap().event, Event::Key(key));
    }
}

#[cfg(test)]
struct ScriptedTerminalEventSource {
    events: std::collections::VecDeque<Event>,
}

#[cfg(test)]
impl TerminalEventSource for ScriptedTerminalEventSource {
    fn poll(&mut self, _timeout: Duration) -> Result<bool, ()> {
        if self.events.is_empty() {
            Err(())
        } else {
            Ok(true)
        }
    }

    fn read(&mut self) -> Result<Event, ()> {
        self.events.pop_front().ok_or(())
    }
}

/// Only the interactive terminal waits here. No initial prompt has been dispatched yet.
pub(super) async fn confirm_workspace_trust(
    handle: &SessionHandle,
    trust: &super::startup_trust::StartupTrust,
    path: &std::path::Path,
    permission: &InteractivePermission,
    input: &mut TerminalEventReceiver,
    view: &mut crate::tui::TuiView,
) -> Result<(), i32> {
    let Some(workspace) = handle.trust_workspace() else {
        return Ok(());
    };
    if handle.workspace_trust().await != shell::WorkspaceTrust::Untrusted {
        return Ok(());
    }
    let pending = match trust.pending_roots(workspace, path).await {
        Ok(roots) => roots,
        Err(_) => {
            trust.restrict(workspace);
            view.system(
                "Cannot read workspace choices. Staying restricted.",
                SystemKind::Error,
            );
            return Ok(());
        }
    };
    if pending.is_empty() {
        return Ok(());
    }
    for root in &pending {
        let mut card =
            crate::tui::startup_trust::TrustCard::new(root, handle.configured_permission_mode());
        if workspace.roots().len() > 1 {
            card.set_directory_scope(workspace.roots().first() != Some(root));
        }
        let choice = prompt_workspace_root(&mut card, permission, input, view).await?;
        if trust.record(workspace, path, root, choice).await.is_err() {
            view.system(
                "Could not save workspace choice. This session stays restricted.",
                SystemKind::Error,
            );
            return Ok(());
        }
        if choice != Some(true) {
            return Ok(());
        }
    }
    if !handle
        .refresh_effective_permission_mode()
        .await
        .2
        .is_trusted()
    {
        trust.restrict(workspace);
        view.system(
            "Workspace still restricted. Check all workspace roots in your user config.",
            SystemKind::Error,
        );
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn trust_paging_rejects_a_queued_choice_until_the_decision_frame() {
    let (permission, _asks) = InteractivePermission::pair();
    let (tx, mut rx) = terminal_event_channel();
    let mut card = crate::tui::startup_trust::TrustCard::new(
        std::path::Path::new(&format!("/work/{}", "folder/".repeat(30))),
        shell::PermissionMode::Default,
    );
    let mut view = crate::tui::TuiView::headless_for_test(42, 10);
    let send = async {
        let mut capture = TerminalEventCapture::default();
        let first = permission.presented_prompt().unwrap();
        for key in std::iter::repeat_n(KeyCode::PageDown, 32).chain([KeyCode::Char('y')]) {
            tx.send(capture.capture(Event::Key(key.into()), Some(first)))
                .unwrap();
        }
        tokio::task::yield_now().await;
        let final_id = permission.presented_prompt().unwrap();
        assert_ne!(first, final_id);
        tx.send(capture.capture(Event::Key(KeyCode::Char('n').into()), Some(final_id)))
            .unwrap();
    };
    let (answer, ()) = tokio::join!(biased; prompt_workspace_root(&mut card, &permission, &mut rx, &mut view), send);
    assert_eq!(answer, Ok(Some(false)));
}

async fn prompt_workspace_root(
    card: &mut crate::tui::startup_trust::TrustCard,
    permission: &InteractivePermission,
    input: &mut TerminalEventReceiver,
    view: &mut crate::tui::TuiView,
) -> Result<Option<bool>, i32> {
    use crate::tui::startup_trust::Action;
    let mut id = uuid::Uuid::now_v7();
    view.draw_with_startup_card(Instant::now(), Some(card))
        .map_err(|_| 2)?;
    // Arm only after paint. Already buffered input cannot grant trust or reach the composer.
    permission.set_presented_prompt(Some(id));
    let result = loop {
        let event = match input.recv(true).await {
            Some(Err(message)) => {
                view.system(message, SystemKind::Error);
                break Err(2);
            }
            Some(Ok(captured)) if captured.blocked_prompt == Some(id) => {
                card.blocked = true;
                if view
                    .draw_with_startup_card(Instant::now(), Some(card))
                    .is_err()
                {
                    break Err(2);
                }
                continue;
            }
            Some(Ok(captured))
                if captured.prompt_id == Some(id)
                    || matches!(captured.event, Event::Resize(..)) =>
            {
                captured.event
            }
            Some(_) => continue,
            None => break Err(2),
        };
        let could_choose = card.choices_visible();
        match card.handle(event) {
            Action::Ignore => continue,
            Action::Exit => break Err(130),
            Action::Skip => break Ok(None),
            Action::Choose(trust) => break Ok(Some(trust)),
            Action::Redraw => {
                if view
                    .draw_with_startup_card(Instant::now(), Some(card))
                    .is_err()
                {
                    break Err(2);
                }
                // The reader drains buffered keys under the previous ID. Never
                // accept a decision queued before the choices became visible.
                if !could_choose && card.choices_visible() {
                    id = uuid::Uuid::now_v7();
                    permission.set_presented_prompt(Some(id));
                }
            }
        }
    };
    permission.set_presented_prompt(None);
    result
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session_loop_with_max_turns<V: SessionView + TerminalEvents>(
    handle: SessionHandle,
    events: SessionEventReceiver,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    input_rx: Option<InputEventReceiver>,
    term_rx: Option<TerminalEventReceiver>,
    first_prompt: Option<String>,
    sampler: SamplerConfig,
    branch: Option<String>,
    factory: SessionFactory,
    config_path: Option<PathBuf>,
    follow_up: FollowUpBehavior,
    skill_user_dir: Option<PathBuf>,
    skill_home: Option<PathBuf>,
    live_auto_compact_threshold: Arc<AtomicU8>,
    theme: ThemePreference,
    run_edit: RunEditCards,
    show_timestamps: ShowTimestamps,
    route_memory: RouteMemory,
    provider_catalog: Option<ProviderCatalog>,
    endpoint_override_notice: Option<&'static str>,
    worktree: WorktreeConfig,
    startup_notices: Vec<String>,
    view: &mut V,
) -> i32 {
    run_session_loop_with_question_rx(
        handle,
        events,
        permission,
        asks_rx,
        None,
        input_rx,
        term_rx,
        first_prompt,
        sampler,
        branch,
        factory,
        config_path,
        follow_up,
        skill_user_dir,
        skill_home,
        live_auto_compact_threshold,
        theme,
        run_edit,
        show_timestamps,
        route_memory,
        provider_catalog,
        endpoint_override_notice,
        worktree,
        startup_notices,
        TerminationSignals::new(),
        view,
    )
    .await
    .0
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session_loop_with_question_rx<V: SessionView + TerminalEvents>(
    handle: SessionHandle,
    mut events: SessionEventReceiver,
    permission: Arc<InteractivePermission>,
    mut asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    mut question_rx: Option<mpsc::UnboundedReceiver<crate::question_ui::QuestionAsk>>,
    mut input_rx: Option<InputEventReceiver>,
    mut term_rx: Option<TerminalEventReceiver>,
    first_prompt: Option<String>,
    sampler: SamplerConfig,
    branch: Option<String>,
    factory: SessionFactory,
    config_path: Option<PathBuf>,
    follow_up: FollowUpBehavior,
    skill_user_dir: Option<PathBuf>,
    skill_home: Option<PathBuf>,
    live_auto_compact_threshold: Arc<AtomicU8>,
    theme: ThemePreference,
    run_edit: RunEditCards,
    show_timestamps: ShowTimestamps,
    route_memory: RouteMemory,
    provider_catalog: Option<ProviderCatalog>,
    endpoint_override_notice: Option<&'static str>,
    worktree: WorktreeConfig,
    startup_notices: Vec<String>,
    mut term_signals: TerminationSignals,
    view: &mut V,
) -> (i32, PathBuf) {
    let mcp_cache = handle.mcp_status();
    let skills_cache = handle.skills_status();
    let catalog = provider_catalog.unwrap_or_else(|| current_only_catalog(&sampler.model));
    let startup_model = match config_path.as_deref() {
        Some(path) => read_startup_model(path).unwrap_or_else(|_| DEFAULT_MODEL.into()),
        None => DEFAULT_MODEL.into(),
    };
    let startup_model = crate::settings_menu::StartupWrite::from(startup_model.as_str());
    let (subagent_submit_tx, subagent_submit_rx) = mpsc::unbounded_channel();
    let (subagent_cancel_tx, subagent_cancel_rx) = mpsc::unbounded_channel();
    let (resume_scan_tx, resume_scan_rx) = mpsc::unbounded_channel();
    let (resume_preview_tx, resume_preview_rx) = mpsc::unbounded_channel();
    let resume_worker = ResumeScanWorker::new(resume_scan_tx);
    let mut rt = SessionRuntime {
        handle,
        permission,
        factory,
        config_path,
        skill_user_dir,
        skill_home,
        queue: PromptQueueView::default(),
        active_ask: None,
        queued_asks: std::collections::VecDeque::new(),
        active_question: None,
        queued_questions: std::collections::VecDeque::new(),
        guidance_editing_prompt: None,
        cancel_wait: None,
        compact_rx: None,
        rewind_rx: None,
        stale_history: false,
        mcp_rx: None,
        mcp_cache,
        skills_rx: None,
        skill_toggle_rx: None,
        skills_cache,
        reload_rx: None,
        deferred_worktrees: None,
        worktree_rx: None,
        delete_rx: None,
        route_receipt: None,
        route_input_queue: std::collections::VecDeque::new(),
        route_request_sequence: 0,
        replaying_route_inputs: false,
        route_input_replay_cancelled: false,
        pending_delete: false,
        pending_rewind: None,
        after_cancel: AfterCancel::None,
        pending_line: None,
        replace_phase: None,
        status: StatusSnapshot {
            model: sampler.model.clone(),
            route_name: "default".into(),
            model_id: sampler.model.clone(),
            reasoning: false,
            thinking: None,
            effort_auto: false,
            thinking_map: std::collections::BTreeMap::new(),
            accepts_images: sampler.accepts_images,
            max_completion_tokens: sampler.max_completion_tokens,
            used_tokens: None,
            cache_usage: Default::default(),
            prompt_cache_enabled: sampler.prompt_cache.enabled,
            context_window: None,
            auto_compact_threshold_percent: sampler.auto_compact_threshold_percent,
            base_url: sampler.base_url.clone(),
            small_model: route_memory.small_model(),
        },
        catalog,
        follow_up,
        running_key: None,
        echoed: HashSet::new(),
        shown_config_warnings: HashSet::new(),
        reported_completed_tasks: HashSet::new(),
        task_refresh_error: None,
        task_completions: None,
        startup_choices: vec![startup_model.clone()],
        startup_model,
        startup_catalog_loaded: false,
        images_omitted_noted: false,
        theme,
        run_edit,
        show_timestamps,
        worktree_mode: worktree.mode,
        worktree_clone_deps: worktree.clone_deps,
        live_auto_compact_threshold,
        route_memory,
        effective_permission: Default::default(),
        in_flight_subagent_cancels: HashSet::new(),
        in_flight_subagent_submits: HashSet::new(),
        subagent_submit_tx,
        subagent_submit_rx,
        subagent_cancel_tx,
        subagent_cancel_rx,
        resume_scan_generation: 0,
        resume_overlay_active: false,
        resume_scanned_paths: std::collections::BTreeMap::new(),
        resume_scan_rx,
        resume_preview_tx,
        resume_preview_rx,
        resume_worker,
        #[cfg(test)]
        resume_scan_hooks: None,
    };
    let initial_items = rt.handle.items().await.ok();
    if let Some(items) = initial_items.as_deref() {
        rt.seed_completed_tasks(items);
    }
    rt.sync_status_from_committed().await;
    let mut rail_tasks = RailTaskRefresh::default();
    // TUI views coalesce dirty state on their frame clock; idle frames do not redraw.
    let mut ticks = tokio::time::interval(view.frame_interval());
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // First fire is one period later, so an idle session is not polled at startup.
    let branch_period = view
        .branch_poll_interval()
        .unwrap_or(Duration::from_secs(3));
    let mut branch_polls =
        tokio::time::interval_at(tokio::time::Instant::now() + branch_period, branch_period);
    branch_polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    for warning in &rt.catalog.warnings {
        if rt.shown_config_warnings.insert(warning.clone()) {
            model_notice(view, &crate::config::catalog_warning(warning));
        }
    }
    if let Some(notice) = endpoint_override_notice {
        ephemeral_info(view, notice, ToastKind::Info);
    }

    publish_model_footer(view, &rt.status, &rt.catalog);
    view.set_header(branch.as_deref(), &rt.handle.cwd());
    view.set_context_window(rt.status.context_window);
    view.set_auto_compact_threshold_percent(sampler.auto_compact_threshold_percent);
    rt.bind_and_sync_effective_permission(view).await;
    view.set_follow_up_behavior(rt.follow_up);
    view.set_theme(rt.theme);
    view.set_run_edit_cards(rt.run_edit);
    view.set_show_timestamps(rt.show_timestamps);
    view.set_queue(&rt.queue);
    view.set_skill_slash_entries(&skill_slash_entries(&rt.skills_cache));
    super::session_ops::bind_view_session_images(view, &rt.handle);
    view.set_prompt_history_directory(rt.handle.session_path().parent());
    crate::tui::prewarm_image_pasteboard();
    match rt.handle.agent_snapshots().await {
        Ok(mut rows) => {
            rows.retain(|row| row.canonical_path != "/root");
            view.set_subagents(&rows);
        }
        Err(_) => session_operation_error(
            view,
            "subagent list unavailable. Retry after the current turn.",
        ),
    }
    let effort_auto = rt.handle.effort_auto();
    if rt.status.effort_auto != effort_auto {
        rt.status.effort_auto = effort_auto;
        publish_model_footer(view, &rt.status, &rt.catalog);
    }
    view.bind_subagent_reader(rt.handle.agent_control());
    rail_tasks.bind_view(&rt.handle, view);
    let mut changes_rx = rt.handle.subscribe_turn_diff();
    let mut changes_open = true;
    publish_bound_changes(view, &rt.handle, &mut changes_rx);
    if let Some(items) = initial_items.as_deref() {
        sync_changes_parent_name_from_items(items, view);
    }
    for notice in startup_notices {
        view.system(&notice, SystemKind::Info);
    }

    if let Some(text) = first_prompt {
        if !text.is_empty() {
            view.echo_user(&text);
            view.begin_turn();
            let prompt_id = send_prompt(&rt.handle, text, rt.route_for_submit(rt.follow_up));
            rt.echoed.insert(prompt_id.clone());
            rt.queue.mark_submitted(prompt_id.clone());
            rt.queue.note_unconfirmed(prompt_id);
            view.set_queue(&rt.queue);
        }
    }

    let code = 'session: loop {
        // This loop is biased toward session events. Flush even under continuous output.
        rt.flush_due_task_completions(view);
        rt.sync_resume_overlay_open(view);
        settle_idle_permissions(&mut rt, view);
        settle_idle_questions(&mut rt, view);
        rt.publish_presented_permission(view);
        if view.take_rail_task_refresh_request() {
            rail_tasks.invalidate();
        }
        rail_tasks.set_demand(view.rail_task_metadata_demand());
        rail_tasks.request(&rt.handle);
        rail_tasks.publish_loading(view);
        let rail_retry_deadline = rail_tasks.retry_deadline();
        let route_input_ready = route_input_receiver_ready(&rt);
        let (switch_rx, health_rx) = match rt.route_receipt.as_mut() {
            Some(RouteReceipt {
                health: Some(check),
                ..
            }) => (None, Some(&mut check.rx)),
            Some(pending) => (Some(&mut pending.rx), None),
            None => (None, None),
        };
        tokio::select! {
            biased;
            code = term_signals.recv() => {
                rt.cancel_resume_scan();
                tokio::select! {
                    biased;
                    code2 = term_signals.recv() => {
                        break 'session code2;
                    }
                    warnings = handle_exit_with_warnings(
                        &rt.handle,
                        cancellable_busy(&rt.queue, &rt.compact_rx, &rt.route_receipt),
                    ) => {
                        view.add_exit_warnings(warnings);
                        break 'session code;
                    }
                }
            }
            ask = asks_rx.recv() => if let Some(ask) = ask {
                if !ask.reply.is_closed() {
                    dismiss_delete_overlay(&mut rt.pending_delete, view);
                    queue_permission_ask(&mut rt, view, ask);
                }
            },
            q_ask = async {
                match question_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if question_rx.is_some() => match q_ask {
                Some(ask) => {
                    if !ask.is_closed() {
                        dismiss_delete_overlay(&mut rt.pending_delete, view);
                        queue_question_ask(&mut rt, view, ask);
                    }
                }
                None => {
                    question_rx = None;
                }
            },
            event = events.recv(), if rt.delete_rx.is_none() => match event {
                Some(event) => {
                    publish_running_tasks(view, &rt.handle, &mut rail_tasks);
                    if rt.owns_rail_task_event(&event) {
                        rail_tasks.observe_task_event(&event);
                    }
                    rt.apply_effective_permission_event(&event, view);
                    view.apply_event(&event);
                    rt.apply_task_lifecycle_event(&event, view).await;
                    if let SessionEvent::SubagentUpdated { snapshot } = &event {
                        if snapshot.canonical_path != "/root" {
                            let drop_permissions = match rt.handle.agent_snapshots().await {
                                Ok(mut rows) => {
                                    rows.retain(|row| row.canonical_path != "/root");
                                    let drop = current_agent_should_drop_permissions(
                                        &rows,
                                        &snapshot.session_id,
                                    );
                                    view.set_subagents(&rows);
                                    drop
                                }
                                Err(_) => {
                                    session_operation_error(view, "subagent list unavailable. Retry after the current turn.");
                                    false
                                }
                            };
                            if drop_permissions {
                                let dropped = drop_agent_permission_asks_for_session(
                                    &mut rt,
                                    view,
                                    &snapshot.session_id,
                                    Some(&snapshot.canonical_path),
                                );
                                if !dropped && rt.active_ask.is_none() {
                                    settle_idle_permissions(&mut rt, view);
                                }
                            }
                        }
                    }
                    rt.apply_prompt_lifecycle(&event, view);
                    events.finish_write();
                    if let SessionEvent::ForkBarrier { done } = &event {
                        if let Some(tx) = done.lock().unwrap_or_else(|p| p.into_inner()).take() {
                            let _ = tx.send(());
                        }
                    }
                    if let SessionEvent::PromptStarted { text, .. } = &event {
                        rt.images_omitted_noted = false;
                        sync_changes_parent_name_for_prompt_started(&rt.handle, text, view).await;
                    }
                    if let SessionEvent::PromptSteered { text, .. } = &event {
                        sync_changes_parent_name_for_prompt_started(&rt.handle, text, view).await;
                    }
                    if matches!(event, SessionEvent::ImagesOmitted) && !rt.images_omitted_noted {
                        rt.images_omitted_noted = true;
                        ephemeral_info(view, "images omitted for this model", ToastKind::Info);
                    }
                    if let SessionEvent::Usage {
                        used_tokens,
                        used_known,
                        last_input_tokens,
                        last_cached_input_tokens,
                        total_input_tokens,
                        total_cached_input_tokens,
                        cache_counts_incomplete,
                        reported_zero,
                    } = &event
                    {
                        rt.status.used_tokens = used_known.then_some(*used_tokens);
                        rt.status.cache_usage = shell::CacheUsageSnapshot {
                            last_input_tokens: *last_input_tokens,
                            last_cached_input_tokens: *last_cached_input_tokens,
                            total_input_tokens: *total_input_tokens,
                            total_cached_input_tokens: *total_cached_input_tokens,
                            cache_counts_incomplete: *cache_counts_incomplete,
                            reported_zero: *reported_zero,
                        };
                    }
                    if rt.route_receipt.is_none() {
                        if let SessionEvent::ModelWindows {
                            context_window,
                            context_window_known,
                            max_completion_tokens,
                        } = &event
                        {
                            let known = sampler::ModelWindows {
                                context_window: *context_window,
                                context_window_known: *context_window_known,
                                max_completion_tokens: *max_completion_tokens,
                            }
                            .known();
                            rt.status.context_window = known;
                            rt.status.max_completion_tokens = *max_completion_tokens;
                            view.set_context_window(known);
                        }
                    }
                    if let SessionEvent::McpServersUpdated {
                        epoch,
                        servers,
                        ..
                    } = &event
                    {
                        if *epoch == rt.handle.extension_snapshot().epoch {
                            rt.mcp_cache = servers.clone();
                            if view.overlay_open(OverlayKind::Mcps) {
                                refresh_mcps_overlay(
                                    view,
                                    &rt.mcp_cache,
                                    &mcp_tools_map(&rt.handle),
                                );
                            }
                        }
                    }
                    if matches!(event, SessionEvent::CommandsChanged { .. }) {
                        sync_skills_cache_and_view(
                            view,
                            &rt.handle,
                            &mut rt.skills_cache,
                            None,
                            rt.skill_user_dir.as_deref(),
                            rt.skill_home.as_deref(),
                        );
                    }
                    if matches!(event, SessionEvent::PromptQueueState { .. }) {
                        rt.queue.apply(&event);
                        view.set_queue(&rt.queue);
                        maybe_clear_idle_cancelling(&rt, view);
                    }
                    if let SessionEvent::SkillInvocationUpdated {
                        prompt_id,
                        error: Some(error),
                        ..
                    } = &event
                    {
                        session_operation_error(
                            view,
                            &format!("skill {prompt_id}: {error}"),
                        );
                    }
                    if let SessionEvent::TurnEnded { outcome, .. } = &event {
                        let status = if matches!(outcome, shell::TurnOutcome::Completed { .. }) {
                            "completed"
                        } else {
                            "failed"
                        };
                        tracing::info!(target: "tandrio::prompt_cache", kind = "prompt_finished",
                            session_id = rt.handle.session_id().as_str(), status);
                        if !matches!(rt.after_cancel, AfterCancel::Exit(_)) {
                            if let Ok(items) = rt.handle.items().await {
                                sync_changes_parent_name_from_items(&items, view);
                            }
                        }
                        // The actor sends TurnEnded before the restore oneshot.
                        // An empty receiver must stay so this arm does not splice.
                        match take_turn_ended_restore(&mut rt.cancel_wait) {
                            TurnEndedRestore::Pending => {}
                            TurnEndedRestore::Settled {
                                splice,
                                exit_ack,
                                ack_clears_unconfirmed,
                            } => {
                                if let Some((restore, rows)) = splice {
                                    apply_restore_rows(view, restore, &rows);
                                }
                                clear_unconfirmed_on_ack(
                                    &mut rt.queue,
                                    view,
                                    ack_clears_unconfirmed,
                                );
                                maybe_clear_idle_cancelling(&rt, view);
                                if exit_ack {
                                    maybe_enter_creating_from_cancel(
                                        &mut rt.replace_phase,
                                        &rt.factory,
                                        view,
                                    );
                                }
                                if let Some(code) = apply_after_cancel(
                                    &mut rt.after_cancel,
                                    &rt.handle,
                                    &mut rt.delete_rx,
                                    view,
                                )
                                .await
                                {
                                    break 'session code;
                                }
                            }
                        }
                    }
                }
                None => {
                    let msg = "session actor exited unexpectedly";
                    view.system(msg, SystemKind::Error);
                    view.add_exit_warnings(vec![msg.to_string()]);
                    break 'session 1;
                }
            },
            restored = async {
                let wait = rt.cancel_wait.as_mut()?;
                let rx = &mut wait.rx;
                rx.await.ok()
            }, if rt.cancel_wait.is_some() => {
                if let Some(pending) = rt.cancel_wait.take() {
                    if let Some(rows) = restored {
                        apply_restore_rows(view, pending.restore, &rows);
                    }
                    clear_unconfirmed_on_ack(
                        &mut rt.queue,
                        view,
                        pending.ack_clears_unconfirmed,
                    );
                    if pending.exit_ack {
                        maybe_enter_creating_from_cancel(
                            &mut rt.replace_phase,
                            &rt.factory,
                            view,
                        );
                    }
                    maybe_clear_idle_cancelling(&rt, view);
                    if let Some(code) = apply_after_cancel(
                        &mut rt.after_cancel,
                        &rt.handle,
                        &mut rt.delete_rx,
                        view,
                    )
                    .await
                    {
                        break 'session code;
                    }
                }
            },
            compact = async {
                match rt.compact_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rt.compact_rx.is_some() => {
                rt.compact_rx = None;
                let status = match &compact {
                    Some(Ok(Ok(true))) => "completed",
                    Some(Ok(Ok(false))) => "empty",
                    _ => "failed",
                };
                tracing::info!(target: "tandrio::prompt_cache", kind = "manual_compaction",
                    session_id = rt.handle.session_id().as_str(), status);
                match compact {
                    Some(Ok(Ok(true))) => {}
                    Some(Ok(Ok(false))) => ephemeral_info(view, "nothing to compact", ToastKind::Info),
                    Some(Ok(Err(err))) => session_operation_error(view, &err),
                    Some(Err(_)) | None => session_operation_error(view, "compact failed. Shorten your prompt or start a new session."),
                }
                maybe_clear_idle_cancelling(&rt, view);
            },
            result = async { switch_rx.expect("guarded switch receipt").await }, if switch_rx.is_some() => {
                if let Some(code) = finish_route_switch(&mut rt, RouteUpdate::Receipt(result), view).await {
                    break 'session code;
                }
                maybe_clear_idle_cancelling(&rt, view);
            },
            mcp = async {
                match rt.mcp_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rt.mcp_rx.is_some() => {
                rt.mcp_rx = None;
                rt.mcp_cache = rt.handle.mcp_status();
                let mcps_open = view.overlay_open(OverlayKind::Mcps);
                match mcp {
                    Some(Ok(Ok(()))) => notify_user(
                        view,
                        mcps_open,
                        "mcp reconnect completed",
                        SystemKind::Info,
                    ),
                    Some(Ok(Err(err))) => notify_user(view, mcps_open, &err, SystemKind::Error),
                    Some(Err(_)) | None => notify_user(
                        view,
                        mcps_open,
                        "mcp reconnect failed",
                        SystemKind::Error,
                    ),
                }
                if mcps_open {
                    refresh_mcps_overlay(
                        view,
                        &rt.mcp_cache,
                        &mcp_tools_map(&rt.handle),
                    );
                }
                maybe_clear_idle_cancelling(&rt, view);
            },
            skills = async {
                match rt.skills_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rt.skills_rx.is_some() => {
                rt.skills_rx = None;
                rt.skills_cache = rt.handle.skills_status();
                view.set_skill_slash_entries(&skill_slash_entries(&rt.skills_cache));
                let result = match skills {
                    Some(Ok(Ok(()))) => Ok(()),
                    Some(Ok(Err(err))) => Err(err),
                    Some(Err(_)) | None => Err("skills reload failed".into()),
                };
                finish_skills_reload(
                    view,
                    SkillReloadContext {
                        skills: &rt.skills_cache,
                        diagnostics: &rt.handle.skills_diagnostics(),
                        cwd: &rt.handle.cwd(),
                        home: dirs::home_dir().as_deref(),
                        user_dir: rt.skill_user_dir.as_deref(),
                        skill_home: rt.skill_home.as_deref(),
                    },
                    result,
                );
                maybe_clear_idle_cancelling(&rt, view);
            },
            reload = async {
                match rt.reload_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rt.reload_rx.is_some() => {
                rt.reload_rx = None;
                sync_skills_cache_and_view(
                    view,
                    &rt.handle,
                    &mut rt.skills_cache,
                    None,
                    rt.skill_user_dir.as_deref(),
                    rt.skill_home.as_deref(),
                );
                match reload {
                    // Partial reloads still arrive as successful actor replies.
                    Some(Ok(Ok(summary))) if summary.contains(" (partial errors: ") => {
                        session_operation_error(view, &format!("Reload partially failed: {summary}"));
                    }
                    Some(Ok(Ok(summary))) => rt.finish_resources_reload(summary, view).await,
                    Some(Ok(Err(err))) => session_operation_error(view, &err),
                    Some(Err(_)) | None => session_operation_error(view, "reload failed. Check config.toml and retry /reload."),
                }
                maybe_clear_idle_cancelling(&rt, view);
            },
            worktree_res = async {
                match rt.worktree_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rt.worktree_rx.is_some() => {
                rt.worktree_rx = None;
                use super::runtime::WorktreeOutput;
                match worktree_res {
                    Some(Ok(Ok(WorktreeOutput::Empty))) => {
                        ephemeral_info(view, crate::worktree::NO_MANAGED_WORKTREES, ToastKind::Info);
                    }
                    Some(Ok(Ok(WorktreeOutput::List { revision, lines }))) => {
                        rt.present_worktrees(view, revision, lines);
                    }
                    Some(Ok(Ok(WorktreeOutput::Report(output)))) => view.system(&output, SystemKind::Info),
                    Some(Ok(Err(err))) => session_operation_error(view, &err),
                    Some(Err(_)) | None => {
                        session_operation_error(view, "worktree task ended unexpectedly. Check git worktree list before retrying.");
                    }
                }
            },
            skill_toggle = async {
                match rt.skill_toggle_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rt.skill_toggle_rx.is_some() => {
                rt.skill_toggle_rx = None;
                match skill_toggle {
                    Some(Ok(Ok(()))) => {
                        sync_skills_cache_and_view(
                            view,
                            &rt.handle,
                            &mut rt.skills_cache,
                            None,
                            rt.skill_user_dir.as_deref(),
                            rt.skill_home.as_deref(),
                        );
                    }
                    Some(Ok(Err(err))) if err == "busy" => {
                        let skills_open = view.overlay_open(OverlayKind::Skills);
                        notify_user(
                            view,
                            skills_open,
                            "saved to config; press r to apply",
                            SystemKind::Error,
                        )
                    }
                    Some(Ok(Err(err))) => {
                        let skills_open = view.overlay_open(OverlayKind::Skills);
                        notify_user(view, skills_open, &err, SystemKind::Error)
                    }
                    Some(Err(_)) | None => {
                        let skills_open = view.overlay_open(OverlayKind::Skills);
                        notify_user(view, skills_open, "skill toggle failed", SystemKind::Error)
                    }
                }
            },
            deleted = async {
                match rt.delete_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rt.delete_rx.is_some() => {
                match deleted {
                    Some(Ok(Ok(()))) => {
                        let deleted_path = rt.handle.session_path();
                        let deleted_cwd = rt.handle.cwd();
                        if let Ok(outcome) = tokio::task::spawn_blocking(move || {
                            crate::worktree::cleanup_managed_worktree_for_deleted_session(
                                &deleted_path,
                                &deleted_cwd,
                            )
                        })
                        .await
                        {
                            if let Some(warning) =
                                crate::worktree::format_managed_worktree_cleanup_warning(&outcome)
                            {
                                view.add_exit_warnings(vec![warning]);
                            }
                        }
                        break 'session 0;
                    }
                    Some(Ok(Err(err))) => {
                        let msg = format!("delete failed: {}. Check session storage permissions before retrying.", err.message);
                        session_operation_error(view, &msg);
                        if err.actor_exited {
                            view.add_exit_warnings(vec![msg]);
                            break 'session 1;
                        }
                        rt.delete_rx = None;
                        if input_rx.is_none() && term_rx.is_none() {
                            let mut warnings = vec![msg];
                            warnings.extend(
                                shutdown_exit_with_warnings(
                                    &rt.handle,
                                    cancellable_busy(
                                        &rt.queue,
                                        &rt.compact_rx,
                                        &rt.route_receipt,
                                    ),
                                )
                                .await,
                            );
                            view.add_exit_warnings(warnings);
                            break 'session 1;
                        }
                    }
                    Some(Err(_)) | None => {
                        let msg = "delete failed";
                        session_operation_error(view, msg);
                        view.add_exit_warnings(vec![msg.to_string()]);
                        break 'session 1;
                    }
                }
            },
            update = async {
                rt.rewind_rx.as_mut().expect("guarded rewind").recv().await
            }, if rt.rewind_rx.is_some() => {
                if !finish_rewind_step(&mut rt, view, update).await {
                    continue;
                }
                publish_running_tasks(view, &rt.handle, &mut rail_tasks);
                view.set_changes(&changes_rx.borrow_and_update());
                if let Some(code) = apply_after_cancel(
                    &mut rt.after_cancel,
                    &rt.handle,
                    &mut rt.delete_rx,
                    view,
                )
                .await
                {
                    break 'session code;
                }
                let _ = maybe_enter_creating_from_waiting(&mut rt.replace_phase, &rt.factory, view);
            },
            prepared = async {
                match rt.replace_phase.as_mut() {
                    Some(SessionReplacePhase::Creating { future, request, .. }) => {
                        let abandon_path = request.abandon_path.clone();
                        let post_replace = request.post_replace.clone();
                        let new_root = request.operation == crate::ui::UiOperation::Clearing;
                        Some((future.as_mut().await, abandon_path, post_replace, request.remember, new_root))
                    }
                    _ => None,
                }
            }, if matches!(rt.replace_phase, Some(SessionReplacePhase::Creating { .. })) => {
                let Some((result, abandon_path, post_replace, remember, new_root)) = prepared else { continue };
                rt.replace_phase = None;
                match result {
                    Ok(mut prepared) => {
                        if let Err(err) = rt.handle.shutdown_subagents().await {
                            let msg = match (post_replace, prepared.worktree_root.as_deref()) {
                                (
                                    PostReplaceAction::Forked {
                                        into_worktree: true,
                                        ..
                                    }
                                    | PostReplaceAction::NewWorktree { .. },
                                    Some(wt_root),
                                ) => format_retained_worktree_error(&err.to_string(), wt_root),
                                _ => err.to_string(),
                            };
                            prepared.guard.discard().await;
                            clear_replace_ui(view);
                            session_operation_error(view, &msg);
                            continue;
                        }
                        let abandon_warning = if abandon_path
                            .as_ref()
                            .is_some_and(|path| path == &rt.handle.session_path())
                        {
                            let abandoned_path = rt.handle.session_path();
                            let abandoned_cwd = rt.handle.cwd();
                            match rt.handle.delete().await {
                                Ok(_) => super::session_ops::cleanup_worktree_after_session_delete(
                                    abandoned_path,
                                    abandoned_cwd,
                                )
                                .await,
                                Err(err) => Some(format!(
                                    "failed to delete abandoned empty session: {err}"
                                )),
                            }
                        } else {
                            None
                        };
                        rt.queued_asks.clear();
                        rt.set_guidance_editing_prompt(None);
                        rt.in_flight_subagent_cancels.clear();
                        rt.in_flight_subagent_submits.clear();
                        while rt.subagent_submit_rx.try_recv().is_ok() {}
                        while rt.subagent_cancel_rx.try_recv().is_ok() {}
                        rail_tasks.cancel();
                        rt.cancel_resume_scan();
                        rt.worktree_rx = None;
                        rt.deferred_worktrees = None;
                        let forked_worktree_root = prepared.worktree_root.clone();
                        let worktree_warnings = std::mem::take(&mut prepared.worktree_warnings);
                        install_prepared_session(
                            &mut rt.handle,
                            &mut events,
                            &mut asks_rx,
                            &mut rt.queue,
                            &mut rt.active_ask,
                            &mut rt.cancel_wait,
                            &mut rt.compact_rx,
                            &mut rt.rewind_rx,
                            &mut rt.mcp_rx,
                            &mut rt.mcp_cache,
                            &mut rt.skills_rx,
                            &mut rt.skill_toggle_rx,
                            &mut rt.skills_cache,
                            &mut rt.reload_rx,
                            &mut rt.delete_rx,
                            &mut rt.route_receipt,
                            &mut rt.route_input_queue,
                            &mut rt.replaying_route_inputs,
                            &mut rt.route_input_replay_cancelled,
                            &mut rt.pending_line,
                            &mut rt.pending_rewind,
                            &mut rt.after_cancel,
                            view,
                            prepared,
                            branch.as_deref(),
                        )
                        .await;
                        cancel_all_question_asks(&mut rt, view);
                        if let Some(rx) = question_rx.as_mut() {
                            while rx.try_recv().is_ok() {}
                        }
                        rail_tasks.bind_view(&rt.handle, view);
                        if let Some(warning) = abandon_warning {
                            session_operation_error(view, &warning);
                        }
                        rt.echoed.clear();
                        rt.reported_completed_tasks.clear();
                        rt.stale_history = false;
                        rt.task_refresh_error = None;
                        rt.task_completions = None;
                        let replaced_items = rt.handle.items().await.ok();
                        if let Some(items) = replaced_items.as_deref() {
                            rt.seed_completed_tasks(items);
                        }
                        rt.running_key = None;
                        rt.status.used_tokens = None;
                        rt.status.context_window = None;
                        rt.status.cache_usage = Default::default();
                        rt.status.effort_auto = rt.handle.effort_auto();
                        rt.status.small_model = rt.route_memory.small_model();
                        rt.bind_and_sync_effective_permission(view).await;
                        refresh_route_chrome(&mut rt, view).await;
                        view.bind_subagent_reader(rt.handle.agent_control());
                        changes_rx = rt.handle.subscribe_turn_diff();
                        changes_open = true;
                        publish_bound_changes(view, &rt.handle, &mut changes_rx);
                        if let Some(items) = replaced_items.as_deref() {
                            sync_changes_parent_name_from_items(items, view);
                        }
                        for warning in super::skill_warnings(&rt.handle, rt.skill_home.as_deref(), new_root) {
                            view.system(&warning, SystemKind::Info);
                        }
                        let preference_saved = remember.is_some_and(|pref| rt.persist_worktree_preference(pref, view));
                        let saved = super::session_ops::PREFERENCE_SAVED;
                        let notice_prefix = if preference_saved { format!("{saved} · ") } else { String::new() };
                        match post_replace {
                            PostReplaceAction::None => {
                                if preference_saved { ephemeral_info(view, saved, ToastKind::Info); }
                            }
                            PostReplaceAction::Forked {
                                source_id,
                                source_cwd,
                                title,
                                into_worktree,
                                source_dirty,
                            } => {
                                let forked_path = rt.handle.session_path();
                                if let Err(err) =
                                    chat::set_manifest_parent_session_id(&forked_path, &source_id)
                                {
                                    tracing::warn!(
                                        %err,
                                        session = %rt.handle.session_id(),
                                        "failed to persist fork parent_session_id"
                                    );
                                }
                                let meta_to_write = if let Some(clean) = title
                                    .as_deref()
                                    .and_then(crate::input::sanitize_fork_title)
                                {
                                    let truncated: String = clean
                                        .chars()
                                        .take(chat::SESSION_PREVIEW_TITLE_CHARS)
                                        .collect();
                                    Some((truncated, true))
                                } else {
                                    replaced_items.as_deref().and_then(derive_auto_fork_title)
                                };
                                if let Some((resolved_title, manual)) = meta_to_write {
                                    if let Err(err) = rt
                                        .handle
                                        .push_item(protocol::ConversationItem::SessionMeta(
                                            protocol::SessionMetaItem {
                                                title: Some(resolved_title),
                                                manual,
                                                creation_source: None,
                                            },
                                        ))
                                        .await
                                    {
                                        session_operation_error(
                                            view,
                                            &format!("failed to name forked session: {err}"),
                                        );
                                    } else {
                                        sync_changes_parent_name(&rt.handle, view).await;
                                    }
                                }
                                let notice = if into_worktree {
                                    let wt_root = forked_worktree_root
                                        .unwrap_or_else(|| rt.handle.cwd());
                                    let clean_cmd = crate::worktree::shell_quote_path(&wt_root);
                                    let dirty_note = if source_dirty {
                                        format!(
                                            " · uncommitted changes stay in {}",
                                            source_cwd.display()
                                        )
                                    } else {
                                        String::new()
                                    };
                                    format!(
                                        "{notice_prefix}Forked from {source_id} into worktree {} (return from {} via /resume; cleanup: `git worktree remove {clean_cmd}`{dirty_note})",
                                        rt.handle.cwd().display(),
                                        source_cwd.display()
                                    )
                                } else {
                                    format!(
                                        "{notice_prefix}Forked from {source_id} · you can continue here (use /resume to return)"
                                    )
                                };
                                ephemeral_info(view, &notice, ToastKind::Info);
                                for warning in worktree_warnings {
                                    view.system(
                                        &format!("worktree warning: {warning}"),
                                        SystemKind::Info,
                                    );
                                }
                            }
                            PostReplaceAction::NewWorktree {
                                source_cwd,
                                source_dirty,
                            } => {
                                let wt_root =
                                    forked_worktree_root.unwrap_or_else(|| rt.handle.cwd());
                                let clean_cmd = crate::worktree::shell_quote_path(&wt_root);
                                let dirty_note = if source_dirty {
                                    format!(
                                        " · uncommitted changes stay in {}",
                                        source_cwd.display()
                                    )
                                } else {
                                    String::new()
                                };
                                let notice = format!(
                                    "{notice_prefix}Started new session in worktree {} (return from {} via /resume; cleanup: `git worktree remove {clean_cmd}`{dirty_note})",
                                    rt.handle.cwd().display(),
                                    source_cwd.display()
                                );
                                ephemeral_info(view, &notice, ToastKind::Info);
                                for warning in worktree_warnings {
                                    view.system(
                                        &format!("worktree warning: {warning}"),
                                        SystemKind::Info,
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        clear_replace_ui(view);
                        session_operation_error(view, &err);
                    }
                }
            },
            scan_ev = rt.resume_scan_rx.recv() => {
                if let Some(ev) = scan_ev {
                    rt.handle_resume_scan_event(ev, view);
                }
            },
            preview_ev = rt.resume_preview_rx.recv() => {
                if let Some(ev) = preview_ev {
                    rt.handle_resume_preview_event(ev, view);
                }
            },
            input = async {
                match input_rx.as_mut() {
                    Some(rx) if route_input_ready => rx.recv().await,
                    Some(rx) => rx.recv_control().await,
                    None => None,
                }
            }, if input_rx.is_some() => match input {
                Some(ev) => {
                    if let Some(code) = term_signals.dispatch(&mut rt, ev, view).await {
                        break 'session code;
                    }
                }
                None => {
                    rt.cancel_resume_scan();
                    input_rx = None;
                    if rt.rewind_rx.is_some() {
                        remember_exit_after_cancel(&mut rt.after_cancel, 0);
                    } else if !delete_pending(&rt.delete_rx, &rt.after_cancel) {
                        let warnings = handle_exit_with_warnings(
                            &rt.handle,
                            cancellable_busy(&rt.queue, &rt.compact_rx, &rt.route_receipt),
                        )
                        .await;
                        view.add_exit_warnings(warnings);
                        break 'session 0;
                    }
                }
            },
            term = async {
                match term_rx.as_mut() {
                    Some(rx) => rx.recv(route_input_ready).await,
                    None => None,
                }
            }, if term_rx.is_some() => match term {
                Some(Err(message)) => view.system(message, SystemKind::Error),
                Some(Ok(ev)) => {
                    publish_running_tasks(view, &rt.handle, &mut rail_tasks);
                    let routed = ev.route(&rt, view);
                    rt.sync_resume_overlay_open(view);
                    match routed {
                        // Only direct terminal input can exercise this host operation.
                        // Do not place it in the route-switch FIFO or a model turn.
                        Some(InputEvent::CloseCompletedSubagent { root_session_id, session_id }) => {
                            rt.close_completed_subagent(&root_session_id, &session_id, view).await;
                        }
                        Some(input) => {
                            if let Some(code) = term_signals.dispatch(&mut rt, input, view).await {
                                break 'session code;
                            }
                        }
                        None => {}
                    }
                }
                None => {
                    rt.cancel_resume_scan();
                    term_rx = None;
                    if rt.rewind_rx.is_some() {
                        remember_exit_after_cancel(&mut rt.after_cancel, 0);
                    } else if !delete_pending(&rt.delete_rx, &rt.after_cancel) {
                        let warnings = handle_exit_with_warnings(
                            &rt.handle,
                            cancellable_busy(&rt.queue, &rt.compact_rx, &rt.route_receipt),
                        )
                        .await;
                        view.add_exit_warnings(warnings);
                        break 'session 0;
                    }
                }
            },
            // Prefer a queued interrupt to a simultaneously ready health reply.
            // A cancelled check no longer needs an actor reply to release the UI.
            blocked = async {
                if rt.route_input_replay_cancelled {
                    None
                } else {
                    health_rx.expect("guarded route health check").await.ok()
                }
            }, if health_rx.is_some() => {
                if let Some(code) = finish_route_switch(&mut rt, RouteUpdate::Health(blocked), view).await {
                    break 'session code;
                }
                maybe_clear_idle_cancelling(&rt, view);
            },
            receipt = rail_tasks.recv(), if rail_tasks.in_flight() => {
                if let Some(snapshot) = receipt.and_then(|receipt| rail_tasks.accept(receipt)) {
                    view.set_rail_task_snapshot(&snapshot);
                }
            },
            _ = async {
                if let Some(deadline) = rail_retry_deadline {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }
            }, if rail_retry_deadline.is_some() => {},
            update = changes_rx.changed(), if changes_open => {
                match update {
                    Ok(()) => view.set_changes(&changes_rx.borrow_and_update()),
                    Err(_) => changes_open = false,
                }
            },
            Some(settled) = rt.subagent_submit_rx.recv() => {
                if settled.root_session_id == rt.handle.session_id() {
                    rt.in_flight_subagent_submits.remove(&(settled.session_id.clone(), settled.draft_generation));
                    if settled.refresh_skills {
                        sync_skills_cache_and_view(
                            view,
                            &rt.handle,
                            &mut rt.skills_cache,
                            None,
                            rt.skill_user_dir.as_deref(),
                            rt.skill_home.as_deref(),
                        );
                    }
                    match settled.outcome {
                        Ok(
                            tools::SubagentUserSubmitOutcome::StartedTurn { .. }
                            | tools::SubagentUserSubmitOutcome::SteeredTurn { .. },
                        ) => {
                            view.subagent_submit_settled(
                                &settled.session_id,
                                settled.draft_generation,
                                Ok(()),
                            );
                        }
                        Ok(tools::SubagentUserSubmitOutcome::ReloadedAndStarted {
                            session_id,
                            ..
                        }) => {
                            view.upgrade_subagent_to_live(&session_id, &settled.agent_path);
                            view.subagent_submit_settled(
                                &session_id,
                                settled.draft_generation,
                                Ok(()),
                            );
                        }
                        Ok(tools::SubagentUserSubmitOutcome::Rejected(reason)) => {
                            view.subagent_submit_settled(
                                &settled.session_id,
                                settled.draft_generation,
                                Err(reason),
                            );
                        }
                        Err(err) => {
                            view.subagent_submit_settled(
                                &settled.session_id,
                                settled.draft_generation,
                                Err(err),
                            );
                        }
                    }
                }
            },
            Some(cancel) = rt.subagent_cancel_rx.recv() => {
                rt.in_flight_subagent_cancels
                    .remove(&(cancel.session_id.clone(), cancel.expected_turn_id.clone()));
                if cancel.root_session_id == rt.handle.session_id() {
                    view.subagent_cancel_settled(&cancel.session_id, cancel.expected_turn_id.as_deref(), cancel.outcome);
                }
            },
            _ = async {
                if let Some(batch) = &rt.task_completions {
                    tokio::time::sleep_until(batch.deadline).await;
                }
            }, if rt.task_completions.is_some() => {
                rt.flush_due_task_completions(view);
            },
            _ = ticks.tick(), if view.needs_frame() || view.needs_running_task_poll() => {
                publish_running_tasks(view, &rt.handle, &mut rail_tasks);
                view.tick(Instant::now());
            },
            _ = branch_polls.tick(), if view.branch_poll_interval().is_some() => {
                view.tick(Instant::now())
            },
        }
    };
    // /new, /resume and /fork can all replace the initial handle.
    let path = rt.handle.session_path();
    (finish_session_loop(view, rt.replace_phase, code), path)
}

impl TerminationSignals {
    // A signal during EOF takes precedence over the normal exit code. Keep
    // polling the bounded cleanup, allowing a second signal to interrupt it.
    async fn dispatch(
        &mut self,
        rt: &mut SessionRuntime,
        input: InputEvent,
        view: &mut dyn SessionView,
    ) -> Option<i32> {
        if !matches!(input, InputEvent::Eof | InputEvent::Error(_)) {
            return rt.dispatch_input(input, view).await;
        }
        let exit = rt.dispatch_input(input, view);
        tokio::pin!(exit);
        tokio::select! {
            result = &mut exit => result,
            code = self.recv() => tokio::select! {
                _ = &mut exit => Some(code),
                next = self.recv() => Some(next),
            },
        }
    }
}

/// Return true only after the whole operation settles, including any refresh.
async fn finish_rewind_step(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
    update: RewindUpdate,
) -> bool {
    let operation = rt.rewind_rx.take();
    match update {
        RewindUpdate::Applied(Some(report)) if report.message == "rewound" => {
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Mcps));
            let _ = view.overlay(OverlayCommand::Close(OverlayKind::Skills));
            refresh_route_chrome(rt, view).await;
            if let Some(prompt) = report.prompt_text.as_deref() {
                view.set_input(prompt);
            }
            view.set_history_notice(Some(crate::ui::HistoryNotice::Refreshing));
            rt.rewind_rx = Some(RewindOperation::refresh(&rt.handle, Some(report), true));
            return false;
        }
        RewindUpdate::Applied(Some(report)) => show_rewind_report(view, &report),
        RewindUpdate::Applied(None) => session_operation_error(
            view,
            "rewind failed. Reopen the session and check its history before retrying.",
        ),
        RewindUpdate::Refreshed(result) => {
            let Some(RewindOperation::Refreshing { report, retry, .. }) = operation else {
                unreachable!()
            };
            match result {
                Ok(items) => {
                    view.replace_items(&items);
                    sync_changes_parent_name_from_items(&items, view);
                    rt.stale_history = false;
                    view.set_history_notice(None);
                    if let Some(report) = report {
                        show_rewind_report(view, &report);
                    } else {
                        ephemeral_info(view, "History refreshed", ToastKind::Info);
                    }
                }
                Err(_) if retry => {
                    rt.rewind_rx = Some(RewindOperation::refresh(&rt.handle, report, false));
                    return false;
                }
                Err(err) => {
                    rt.stale_history = true;
                    let prefix = if report.is_some() { "Rewound. " } else { "" };
                    let msg = format!("{prefix}History outdated · F5 or /rewind retry · {err}");
                    view.set_history_notice(Some(crate::ui::HistoryNotice::Outdated(msg.clone())));
                    if let Some(mut report) = report {
                        report.message = msg;
                        show_rewind_report(view, &report);
                    } else {
                        session_operation_error(view, &msg);
                    }
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod route_input_tests {
    use super::*;
    use crate::session_ui_tests::runtime_with_mailbox;
    use crate::tui::TuiView;
    use shell::{RouteChange, SessionCommand};

    async fn pending_switch() -> (
        SessionRuntime,
        TuiView,
        mpsc::UnboundedReceiver<SessionCommand>,
        tokio::sync::oneshot::Sender<Result<RouteChange, String>>,
    ) {
        let (mut rt, mut commands) = runtime_with_mailbox();
        let mut view = TuiView::headless_for_test(90, 24);
        rt.catalog = current_only_catalog("gpt-5");
        let mut other = rt.catalog.providers[0].models[0].clone();
        other.id = "other".into();
        other.name = "other".into();
        rt.catalog.providers[0].models.push(other);
        rt.dispatch_input(InputEvent::Line("/model gpt-5".into()), &mut view)
            .await;
        let SessionCommand::SetRoute { respond_to, .. } = commands.try_recv().unwrap() else {
            panic!("expected route request")
        };
        (rt, view, commands, respond_to)
    }

    async fn finish_pending(rt: &mut SessionRuntime, view: &mut TuiView) {
        let pending = rt.route_receipt.as_mut().unwrap();
        let result = (&mut pending.rx).await;
        assert!(finish_route_switch(rt, RouteUpdate::Receipt(result), view)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn bg_p1_subagent_close_rejects_generic_input_and_route_replay() {
        let (mut rt, mut view, mut commands, _reply) = pending_switch().await;
        let root_session_id = rt.handle.session_id();
        let session_id = uuid::Uuid::now_v7().to_string();
        let text = format!("/subagents close {session_id}");
        view.bind_permission_session(&root_session_id, None);
        rt.dispatch_input(
            InputEvent::CloseCompletedSubagent {
                root_session_id: root_session_id.clone(),
                session_id: session_id.clone(),
            },
            &mut view,
        )
        .await;
        assert!(rt.route_input_queue.is_empty());
        rt.route_receipt = None;
        for line in [
            text.as_str(),
            "/subagents close",
            "/subagents close /root/worker",
        ] {
            rt.dispatch_input(InputEvent::Line(line.to_owned()), &mut view)
                .await;
        }
        for event in [InputEvent::QueueSubmit, InputEvent::SteerSubmit] {
            view.set_input(&text);
            rt.dispatch_input(event, &mut view).await;
        }
        rt.close_completed_subagent("stale-root", &session_id, &mut view)
            .await;
        assert!(rt.route_input_queue.is_empty());
        assert!(!rt.queue.has_unconfirmed());
        assert!(
            commands.try_recv().is_err(),
            "close reached the prompt queue"
        );
    }

    #[tokio::test]
    async fn subagent_submissions_reject_tree_operations_without_queueing_or_losing_drafts() {
        use crate::session_ui::{RewindOperation, SessionReplaceRequest};
        use crate::session_ui_tests::test_subagent_snapshot;
        let (mut rt, mut view, _commands, _reply) = pending_switch().await;
        let root_id = rt.handle.session_id();
        view.set_subagents(&[test_subagent_snapshot(
            &root_id,
            "child",
            "/root/child",
            tools::AgentStatus::Running,
            Some("turn"),
        )]);
        view.open_live_subagent("child".into());
        view.set_input("unsent draft");
        for operation in ["model", "replace", "delete", "rewind", "reload"] {
            match operation {
                "model" => assert!(rt.route_receipt.is_some()),
                "replace" => {
                    rt.replace_phase =
                        Some(SessionReplacePhase::Cancelling(SessionReplaceRequest {
                            operation: crate::session_ui::UiOperation::Clearing,
                            cwd: None,
                            resume_path: None,
                            abandon_path: None,
                            create_worktree: None,
                            remember: None,
                            post_replace: PostReplaceAction::None,
                        }))
                }
                "delete" => rt.delete_rx = Some(tokio::sync::oneshot::channel().1),
                "rewind" => {
                    rt.rewind_rx =
                        Some(RewindOperation::Applying(tokio::sync::oneshot::channel().1))
                }
                "reload" => rt.reload_rx = Some(tokio::sync::oneshot::channel().1),
                _ => unreachable!(),
            }
            for event in [
                InputEvent::SubagentSubmit {
                    root_session_id: root_id.clone(),
                    session_id: "child".into(),
                    agent_path: "/root/child".into(),
                    expected_turn_id: Some("turn".into()),
                    draft_generation: 1,
                    submission: crate::ui::Submission {
                        text: "unsent draft".into(),
                        command_text: "unsent draft".into(),
                        image_spans: vec![],
                    },
                },
                InputEvent::SubagentSkillInvoke {
                    root_session_id: root_id.clone(),
                    session_id: "child".into(),
                    agent_path: "/root/child".into(),
                    expected_turn_id: Some("turn".into()),
                    draft_generation: 2,
                    name: "check".into(),
                    args: String::new(),
                    original_input: "/check".into(),
                    image_spans: vec![],
                },
            ] {
                view.toast = None;
                rt.dispatch_input(event, &mut view).await;
                assert_eq!(
                    view.toast.as_ref().map(|t| t.text.as_str()),
                    Some("session operation in progress. Wait for it to finish and try again."),
                    "{operation}"
                );
                assert_eq!(view.input_text(), "unsent draft");
                assert!(
                    rt.route_input_queue.is_empty() && rt.in_flight_subagent_submits.is_empty()
                );
            }
            rt.route_receipt = None;
            rt.replace_phase = None;
            rt.delete_rx = None;
            rt.rewind_rx = None;
            rt.reload_rx = None;
        }
    }

    #[tokio::test]
    async fn route_fifo_replays_noop_then_healthy_failure_with_attachments_once() {
        let (mut rt, mut view, mut commands, first) = pending_switch().await;
        let span = protocol::ImageSpan {
            id: "attachment".into(),
            start: 0,
            end: "[Image #1]".len(),
            placeholder: "[Image #1]".into(),
            image: protocol::ImageRef::path("/tmp/attachment.png"),
        };
        for input in [
            InputEvent::Line("/model other".into()),
            InputEvent::Line("first".into()),
            InputEvent::ComposerSubmit(crate::ui::Submission {
                text: "[Image #1] second".into(),
                command_text: "second".into(),
                image_spans: vec![span.clone()],
            }),
            InputEvent::Line("third".into()),
        ] {
            rt.dispatch_input(input, &mut view).await;
        }
        assert_eq!(rt.route_input_queue.len(), 4);
        first.send(Ok(RouteChange::Unchanged)).unwrap();
        finish_pending(&mut rt, &mut view).await;
        let SessionCommand::SetRoute {
            model_id,
            respond_to,
            ..
        } = commands.try_recv().unwrap()
        else {
            panic!("no-op must release the next switch")
        };
        assert_eq!(model_id, "other");
        assert_eq!(rt.route_input_queue.len(), 3);
        assert!(commands.try_recv().is_err());
        respond_to.send(Err("model switch failed".into())).unwrap();
        finish_failed_switch(&mut rt, &mut view, &mut commands, Some(false)).await;
        for (expected, spans) in [
            ("first", vec![]),
            ("[Image #1] second", vec![span]),
            ("third", vec![]),
        ] {
            let SessionCommand::Prompt {
                text, image_spans, ..
            } = commands.try_recv().unwrap()
            else {
                panic!("expected replayed prompt")
            };
            assert_eq!(text, expected);
            assert_eq!(image_spans, spans);
        }
        assert_eq!(rt.status.model_id, "gpt-5");
        assert!(rt.route_input_queue.is_empty());
        assert!(commands.try_recv().is_err());
    }

    async fn finish_failed_switch(
        rt: &mut SessionRuntime,
        view: &mut TuiView,
        commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
        blocked: Option<bool>,
    ) {
        finish_pending(rt, view).await;
        let SessionCommand::SamplingBlocked { respond_to } = commands.try_recv().unwrap() else {
            panic!("expected a sampling state check before replay")
        };
        if let Some(blocked) = blocked {
            respond_to.send(blocked).unwrap();
        } else {
            drop(respond_to);
        }
        let check = rt.route_receipt.as_mut().unwrap().health.as_mut().unwrap();
        let result = (&mut check.rx).await.ok();
        assert!(finish_route_switch(rt, RouteUpdate::Health(result), view)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn route_fifo_rejects_blocked_or_unknown_sampling_without_retry() {
        for blocked in [Some(true), None] {
            let (mut rt, mut view, mut commands, receipt) = pending_switch().await;
            for text in ["first", "second"] {
                rt.dispatch_input(InputEvent::Line(text.into()), &mut view)
                    .await;
            }
            receipt.send(Err("route save failed".into())).unwrap();
            finish_failed_switch(&mut rt, &mut view, &mut commands, blocked).await;
            let reason = if blocked.is_some() {
                "sampling is blocked"
            } else {
                "route is unconfirmed"
            };
            let notice = &view.toast.as_ref().unwrap().text;
            assert!(notice.contains(reason));
            assert!(notice.ends_with("(2 of 2)"));
            assert!(rt.route_input_queue.is_empty());
            assert!(commands.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn route_fifo_rejects_cancelled_and_missing_receipts() {
        for cancelled in [true, false] {
            let (mut rt, mut view, mut commands, receipt) = pending_switch().await;
            rt.dispatch_input(InputEvent::Line("held".into()), &mut view)
                .await;
            if cancelled {
                receipt.send(Err("cancelled".into())).unwrap();
            } else {
                drop(receipt);
            }
            tokio::time::timeout(Duration::from_secs(1), finish_pending(&mut rt, &mut view))
                .await
                .expect("no health query for an unconfirmed or cancelled request");
            assert!(rt.route_input_queue.is_empty());
            assert!(commands.try_recv().is_err());
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn rewind_refresh_failure_preserves_history_and_retry_only_reads() {
    use shell::SessionCommand;
    let (mut rt, mut commands) = crate::session_ui_tests::runtime_with_mailbox();
    let mut view = crate::tui::TuiView::headless_for_test(90, 24);
    view.echo_user("preserved history");
    let report = shell::RewindReport {
        message: "rewound".into(),
        ..Default::default()
    };
    let (done, ()) = tokio::join!(
        finish_rewind_step(
            &mut rt,
            &mut view,
            RewindUpdate::Applied(Some(Box::new(report))),
        ),
        async {
            if let Some(SessionCommand::ReadConfig { respond_to }) = commands.recv().await {
                drop(respond_to);
            } else {
                panic!("expected config snapshot before history refresh");
            }
        }
    );
    assert!(!done);
    for done in [false, true] {
        let SessionCommand::GetItems { respond_to } = commands.try_recv().unwrap() else {
            panic!("expected history read")
        };
        assert!(tokio::time::timeout(
            Duration::from_millis(1),
            rt.rewind_rx.as_mut().unwrap().recv()
        )
        .await
        .is_err());
        let _ = respond_to.send(Err("unavailable".to_owned()));
        let update = rt.rewind_rx.as_mut().unwrap().recv().await;
        assert_eq!(finish_rewind_step(&mut rt, &mut view, update).await, done);
    }
    assert!(rt.stale_history);
    view.draw().unwrap();
    assert!(view
        .test_backend()
        .to_string()
        .contains("preserved history"));
    view.set_input("unsent draft");
    let key = crossterm::event::KeyEvent::from(KeyCode::F(5));
    let input = view.handle_crossterm(Event::Key(key)).unwrap();
    rt.dispatch_input(input, &mut view).await;
    let SessionCommand::GetItems { respond_to } = commands.try_recv().unwrap() else {
        panic!("retry repeated rewind")
    };
    for event in [InputEvent::QueueSubmit, InputEvent::SteerSubmit] {
        rt.dispatch_input(event, &mut view).await;
        assert_eq!(view.input_text(), "unsent draft");
        assert!(commands.try_recv().is_err());
    }
    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
    let update = rt.rewind_rx.as_mut().unwrap().recv().await;
    assert!(finish_rewind_step(&mut rt, &mut view, update).await);
    assert!(!rt.stale_history);
    assert!(rt.rewind_rx.is_none());
    assert_eq!(view.input_text(), "unsent draft");
    assert_eq!(view.toast.as_ref().unwrap().text, "History refreshed");
    assert!(commands.try_recv().is_err());
}

#[cfg(test)]
#[test]
fn rail7b2_closed_reply_drops_bound_input() {
    use crate::tui::test_support::key;
    let mut rt = crate::session_ui_tests::test_runtime();
    let mut v = crate::tui::TuiView::headless_for_test(100, 30);
    let (reply, rx) = tokio::sync::oneshot::channel();
    let id = uuid::Uuid::now_v7();
    let ask = PermissionAsk {
        prompt_id: id,
        name: "bash".into(),
        summary: "cargo test".into(),
        preview: None,
        grant: None,
        reply: crate::permission_ui::PermissionAskReply::Standard(reply),
    };
    super::session_ops::queue_permission_ask(&mut rt, &mut v, ask);
    v.draw().unwrap();
    rt.publish_presented_permission(&v);
    let late = TerminalEventCapture::default().capture(key('n'), Some(id));
    drop(rx);
    assert!(late.route(&rt, &mut v).is_none());
}

#[cfg(test)]
#[test]
fn rail7b2_legacy_press_stays_with_first_view_until_release_or_idle() {
    use crate::tui::test_support::{key, key_code};
    use crate::ui::PermissionAction;
    use crossterm::event::KeyEvent;

    for held in [
        KeyCode::Char('y'),
        KeyCode::Char('a'),
        KeyCode::Char('1'),
        KeyCode::Enter,
        KeyCode::Char('n'),
        KeyCode::Esc,
        KeyCode::F(6),
    ] {
        let mut rt = crate::session_ui_tests::test_runtime();
        let mut v = crate::tui::TuiView::headless_for_test(120, 36);
        v.root_session_id = "root".into();
        v.set_subagents(&[crate::session_ui_tests::test_subagent_snapshot(
            "root",
            "child",
            "/root/reviewer",
            tools::AgentStatus::Running,
            Some("turn"),
        )]);
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        let id = uuid::Uuid::now_v7();
        let mut preview = tools::PermissionPreview::new("call", "cargo test");
        preview.source_session_id = Some("child".into());
        preview.source_agent_path = Some("/root/reviewer".into());
        let ask = PermissionAsk {
            prompt_id: id,
            name: "bash".into(),
            summary: "cargo test".into(),
            preview: Some(preview),
            grant: Some(tools::PermissionGrant::Command {
                command: "cargo test".into(),
            }),
            reply: crate::permission_ui::PermissionAskReply::Standard(reply),
        };
        super::session_ops::queue_permission_ask(&mut rt, &mut v, ask);
        v.draw().unwrap();
        rt.publish_presented_permission(&v);
        let mut reader = TerminalEventCapture::default();
        let first = Instant::now();
        let switch = reader.capture_at(key_code(KeyCode::F(6)), Some(id), first);
        let queued =
            (held != KeyCode::F(6)).then(|| reader.capture_at(key_code(held), Some(id), first));
        assert!(switch.route(&rt, &mut v).is_none());
        rt.publish_presented_permission(&v);
        assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        if let Some(queued) = queued {
            assert!(queued.route(&rt, &mut v).is_none());
        }
        let mut now = Instant::now();
        for _ in 0..12 {
            now += Duration::from_millis(100);
            let press = reader.capture_at(key_code(held), Some(id), now);
            assert_eq!(
                press.route(&rt, &mut v),
                None,
                "held {held:?} crossed views"
            );
            assert_eq!(
                v.active_subagent_path(),
                Some("/root/reviewer"),
                "held F6 bounced"
            );
        }
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let (other, action) = if held == KeyCode::Char('y') {
            ('n', PermissionAction::Deny)
        } else {
            ('y', PermissionAction::AllowOnce)
        };
        assert_eq!(
            reader
                .capture_at(key(other), Some(id), now)
                .route(&rt, &mut v),
            Some(InputEvent::PermissionAction {
                prompt_id: id,
                action
            })
        );
        if matches!(held, KeyCode::Char('y') | KeyCode::Esc | KeyCode::F(6)) {
            let release = Event::Key(KeyEvent::new_with_kind(
                held,
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ));
            assert!(reader
                .capture_at(release, Some(id), now)
                .route(&rt, &mut v)
                .is_none());
        } else {
            now += crate::ui::LEGACY_KEY_IDLE_UNLOCK;
        }
        let fresh = reader
            .capture_at(key_code(held), Some(id), now)
            .route(&rt, &mut v);
        if held == KeyCode::F(6) {
            assert!(fresh.is_none());
            assert_eq!(v.active_subagent_path(), Some("/root/reviewer"));
        } else {
            let action = match held {
                KeyCode::Char('a') => PermissionAction::AllowSession,
                KeyCode::Char('n') | KeyCode::Esc => PermissionAction::Deny,
                _ => PermissionAction::AllowOnce,
            };
            assert_eq!(
                fresh,
                Some(InputEvent::PermissionAction {
                    prompt_id: id,
                    action
                })
            );
        }
    }
}
