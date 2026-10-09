use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use agent::AgentDefinition;
use mcp::McpServerInfo;
use protocol::ConversationItem;
use shell::{
    sampler_config_from_route, AgentHost, HostError, RestoredQueueItem, RewindReport,
    SessionCommand, SessionEventReceiver, SessionHandle, SessionWiring,
};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot};
use tools::PermissionDecision;

use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::tui::{skill_slash_entries, SystemKind};
use crate::ui::{OverlayCommand, OverlayKind, PromptQueueView, SessionView};

use super::restore::{apply_planned_restore, plan_restore, RestoreCapture};
use super::runtime::{AfterCancel, CancelWait, RouteMemory};
use super::UiOperation;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionReplaceRequest {
    pub(crate) operation: UiOperation,
    pub(crate) resume_path: Option<PathBuf>,
    pub(crate) abandon_path: Option<PathBuf>,
}

pub(crate) enum SessionReplacePhase {
    WaitingForOperation(SessionReplaceRequest),
    Cancelling(SessionReplaceRequest),
    Creating {
        request: SessionReplaceRequest,
        future: SessionCreateFuture,
        subagents_stopped: bool,
    },
}

pub(crate) type SessionCreateFuture =
    Pin<Box<dyn Future<Output = Result<PreparedSession, String>> + Send>>;
pub(crate) type SessionFactory = Arc<dyn Fn(Option<PathBuf>) -> SessionCreateFuture + Send + Sync>;

pub(crate) struct UninstalledHandleGuard {
    handle: Option<SessionHandle>,
}

impl UninstalledHandleGuard {
    pub(crate) fn capture(handle: SessionHandle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    pub(crate) fn take(&mut self) -> Option<SessionHandle> {
        self.handle.take()
    }
}

impl Drop for UninstalledHandleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.send(SessionCommand::Shutdown);
        }
    }
}

pub(crate) struct PreparedSession {
    pub(crate) guard: UninstalledHandleGuard,
    pub(crate) events: SessionEventReceiver,
    pub(crate) items: Vec<ConversationItem>,
}

impl PreparedSession {
    pub(crate) async fn from_handle(handle: SessionHandle) -> Result<Self, String> {
        let guard = UninstalledHandleGuard::capture(handle);
        let events = guard
            .handle
            .as_ref()
            .ok_or_else(|| "replacement handle missing".to_string())?
            .subscribe()
            .map_err(|err| format!("{err:?}"))?;
        let items = guard
            .handle
            .as_ref()
            .ok_or_else(|| "replacement handle missing".to_string())?
            .items()
            .await?;
        Ok(Self {
            guard,
            events,
            items,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplaceBusy {
    pub(crate) queue: bool,
    pub(crate) compact: bool,
    pub(crate) rewind: bool,
}

impl ReplaceBusy {
    fn from_state(
        queue: &PromptQueueView,
        compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
        rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    ) -> Self {
        Self {
            queue: queue.busy(),
            compact: compact_rx.is_some(),
            rewind: rewind_rx.is_some(),
        }
    }
}

pub(crate) fn start_session_replace(
    request: SessionReplaceRequest,
    busy: ReplaceBusy,
    factory: &SessionFactory,
) -> SessionReplacePhase {
    if busy.rewind {
        SessionReplacePhase::WaitingForOperation(request)
    } else if busy.queue || busy.compact {
        SessionReplacePhase::Cancelling(request)
    } else {
        enter_creating(request, factory)
    }
}

pub(crate) fn enter_creating(
    request: SessionReplaceRequest,
    factory: &SessionFactory,
) -> SessionReplacePhase {
    let future = factory(request.resume_path.clone());
    SessionReplacePhase::Creating {
        request,
        future,
        subagents_stopped: false,
    }
}

pub(crate) fn advance_cancelling_to_creating(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
) -> bool {
    match phase.take() {
        Some(SessionReplacePhase::Cancelling(request)) => {
            *phase = Some(enter_creating(request, factory));
            true
        }
        other => {
            *phase = other;
            false
        }
    }
}

pub(crate) fn advance_waiting_to_creating(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
) -> bool {
    match phase.take() {
        Some(SessionReplacePhase::WaitingForOperation(request)) => {
            *phase = Some(enter_creating(request, factory));
            true
        }
        other => {
            *phase = other;
            false
        }
    }
}

pub(crate) fn apply_replace_phase_to_view(phase: &SessionReplacePhase, view: &mut dyn SessionView) {
    view.set_session_replace_pending(true);
    match phase {
        SessionReplacePhase::Creating { request, .. } => {
            view.set_ui_operation(Some(request.operation));
        }
        SessionReplacePhase::Cancelling(_) => view.set_cancelling(),
        SessionReplacePhase::WaitingForOperation(_) => {}
    }
}

pub(crate) fn clear_replace_ui(view: &mut dyn SessionView) {
    view.set_ui_operation(None);
    view.set_session_replace_pending(false);
}

pub(crate) fn cancellable_busy(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
) -> bool {
    queue.busy() || compact_rx.is_some()
}

pub(crate) fn ctrl_c_work_outstanding(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    has_ask: bool,
    extension_busy: bool,
) -> bool {
    queue.running_prompt_id.is_some() || compact_rx.is_some() || has_ask || extension_busy
}

pub(crate) fn handle_ctrl_c(
    handle: &SessionHandle,
    active_ask: &mut Option<PermissionAsk>,
    cancel_wait: &mut Option<CancelWait>,
    work_outstanding: bool,
    drop_queue: bool,
    quiet_drop: bool,
    restore: Option<RestoreCapture>,
) -> Option<i32> {
    if let Some(wait) = cancel_wait.as_mut() {
        if wait.exit_ack {
            wait.restore = None;
            return Some(1);
        }
        return None;
    }
    if let Some(ask) = active_ask.take() {
        let _ = ask.reply.send(PermissionDecision::Cancelled);
    }
    if work_outstanding || quiet_drop {
        let exit_ack = !quiet_drop || work_outstanding;
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue,
            quiet_drop,
            respond_to: tx,
        });
        *cancel_wait = Some(CancelWait {
            rx,
            restore,
            exit_ack,
            ack_clears_unconfirmed: quiet_drop,
        });
    }
    None
}

pub(crate) fn apply_restore_rows(
    view: &mut dyn SessionView,
    capture: Option<RestoreCapture>,
    rows: &[RestoredQueueItem],
) {
    if let Some(capture) = capture {
        let current = view.input_draft();
        match plan_restore(&current, &capture, rows) {
            Ok(apply) => apply_planned_restore(view, apply),
            Err(message) => view.system(message, SystemKind::Error),
        }
    }
}

pub(crate) enum TurnEndedRestore {
    Pending,
    Settled {
        splice: Option<(Option<RestoreCapture>, Vec<RestoredQueueItem>)>,
        exit_ack: bool,
        ack_clears_unconfirmed: bool,
    },
}

pub(crate) fn take_turn_ended_restore(wait: &mut Option<CancelWait>) -> TurnEndedRestore {
    let probed = match wait.as_mut() {
        None => None,
        Some(pending) if pending.restore.is_none() => {
            Some((None, pending.exit_ack, pending.ack_clears_unconfirmed, true))
        }
        Some(pending) => match pending.rx.try_recv() {
            Ok(rows) => {
                let exit_ack = pending.exit_ack;
                let clear = pending.ack_clears_unconfirmed;
                let restore = pending.restore.take();
                Some((Some((restore, rows)), exit_ack, clear, true))
            }
            Err(oneshot::error::TryRecvError::Empty) => Some((None, false, false, false)),
            Err(oneshot::error::TryRecvError::Closed) => {
                Some((None, pending.exit_ack, pending.ack_clears_unconfirmed, true))
            }
        },
    };
    match probed {
        None => TurnEndedRestore::Settled {
            splice: None,
            exit_ack: true,
            ack_clears_unconfirmed: false,
        },
        Some((_, _, _, false)) => TurnEndedRestore::Pending,
        Some((splice, exit_ack, ack_clears_unconfirmed, true)) => {
            wait.take();
            TurnEndedRestore::Settled {
                splice,
                exit_ack,
                ack_clears_unconfirmed,
            }
        }
    }
}

pub(crate) fn delete_pending(
    delete_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    after_cancel: &AfterCancel,
) -> bool {
    delete_rx.is_some() || matches!(after_cancel, AfterCancel::Delete)
}

pub(crate) fn dismiss_delete_overlay(open: &mut bool, view: &mut dyn SessionView) {
    *open = false;
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Delete));
}

pub(crate) fn maybe_enter_creating_from_cancel(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    view: &mut dyn SessionView,
) -> bool {
    if advance_cancelling_to_creating(phase, factory) {
        if let Some(phase) = phase.as_ref() {
            apply_replace_phase_to_view(phase, view);
        }
        true
    } else {
        false
    }
}

pub(crate) fn maybe_enter_creating_from_waiting(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    view: &mut dyn SessionView,
) -> bool {
    if advance_waiting_to_creating(phase, factory) {
        if let Some(phase) = phase.as_ref() {
            apply_replace_phase_to_view(phase, view);
        }
        true
    } else {
        false
    }
}

pub(crate) fn finish_session_loop(
    view: &mut dyn SessionView,
    replace_phase: Option<SessionReplacePhase>,
    code: i32,
) -> i32 {
    drop(replace_phase);
    clear_replace_ui(view);
    code
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn request_session_replace(
    request: SessionReplaceRequest,
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    cancel_wait: &mut Option<CancelWait>,
    replace_phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    view: &mut dyn SessionView,
) {
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Mcps));
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Skills));
    let busy = ReplaceBusy::from_state(queue, compact_rx, rewind_rx);
    if (busy.queue || busy.compact) && !busy.rewind {
        request_cancel(handle, cancel_wait);
    }
    let phase = start_session_replace(request, busy, factory);
    apply_replace_phase_to_view(&phase, view);
    *replace_phase = Some(phase);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn install_prepared_session(
    handle: &mut SessionHandle,
    events: &mut SessionEventReceiver,
    asks_rx: &mut mpsc::UnboundedReceiver<PermissionAsk>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_wait: &mut Option<CancelWait>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    mcp_cache: &mut Vec<McpServerInfo>,
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skill_toggle_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &mut Vec<SkillInfo>,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    pending_line: &mut Option<String>,
    pending_rewind: &mut Option<u64>,
    after_cancel: &mut AfterCancel,
    view: &mut dyn SessionView,
    mut prepared: PreparedSession,
    branch: Option<&str>,
) {
    let Some(new_handle) = prepared.guard.take() else {
        view.system("replacement handle missing", SystemKind::Error);
        clear_replace_ui(view);
        return;
    };
    handle.send(SessionCommand::Shutdown);
    *handle = new_handle;
    *events = prepared.events;
    *queue = PromptQueueView::default();
    *active_ask = None;
    *cancel_wait = None;
    *compact_rx = None;
    *rewind_rx = None;
    *mcp_rx = None;
    *mcp_cache = handle.mcp_status();
    *skills_rx = None;
    *skill_toggle_rx = None;
    *skills_cache = handle.skills_status();
    *delete_rx = None;
    *pending_line = None;
    *pending_rewind = None;
    *after_cancel = AfterCancel::None;
    while asks_rx.try_recv().is_ok() {}
    apply_replaced_session_to_view(view, queue, &prepared.items);
    view.set_header(branch, &handle.cwd());
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
    bind_view_session_images(view, handle);
}

pub(crate) fn bind_view_session_images(view: &mut dyn SessionView, handle: &SessionHandle) {
    view.set_session_image_store(&handle.session_id(), handle.image_store());
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn host_session_factory(
    cwd: PathBuf,
    definition: AgentDefinition,
    memory: RouteMemory,
    permission: Arc<InteractivePermission>,
    max_turns: Option<u32>,
    wiring: SessionWiring,
    live: Arc<AtomicU8>,
) -> SessionFactory {
    Arc::new(move |resume_path| {
        let cwd = cwd.clone();
        let definition = definition.clone();
        let memory = memory.clone();
        let permission = permission.clone();
        let wiring = wiring.clone();
        let live = live.clone();
        Box::pin(async move {
            let resume = resume_path.is_some();
            let chosen = memory.for_call(resume);
            let percent = live.load(Ordering::SeqCst);
            let sampler = sampler_config_from_route(&chosen, percent)?;
            let mut wiring = wiring;
            wiring.routes = memory.routes();
            wiring.default_thinking_level = memory.default_thinking_level();
            wiring.startup_route = Some(memory.startup.clone());
            wiring.live_route = Some(memory.live.clone());
            wiring.active_route = Some(chosen);
            let handle = AgentHost::new_session_with_max_turns(
                cwd,
                definition,
                sampler,
                permission,
                resume_path,
                max_turns,
                wiring,
            )
            .await
            .map_err(|err| err.to_string())?;
            PreparedSession::from_handle(handle).await
        })
    })
}

pub(crate) fn session_busy(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
) -> bool {
    queue.busy() || compact_rx.is_some() || rewind_rx.is_some()
}

pub(crate) fn reject_compact_message(compact_running: bool) -> &'static str {
    if compact_running {
        "compact is already running"
    } else {
        "a turn or queued prompt is already pending"
    }
}

pub(crate) fn reject_rewind_message(rewind_running: bool) -> &'static str {
    if rewind_running {
        "rewind is already running"
    } else {
        "a turn or queued prompt is already pending"
    }
}

pub async fn handle_clear<F, Fut>(
    handle: &SessionHandle,
    turn_running: bool,
    create_new: F,
) -> Result<(SessionHandle, SessionEventReceiver), String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<SessionHandle, HostError>>,
{
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    handle
        .shutdown_subagents()
        .await
        .map_err(|err| err.to_string())?;
    let new_handle = create_new().await.map_err(|err| err.to_string())?;
    let mut guard = UninstalledHandleGuard::capture(new_handle);
    let events = guard
        .handle
        .as_ref()
        .ok_or_else(|| "replacement handle missing".to_string())?
        .subscribe()
        .map_err(|err| format!("{err:?}"))?;
    let new_handle = guard
        .take()
        .ok_or_else(|| "replacement handle missing".to_string())?;
    handle.send(SessionCommand::Shutdown);
    Ok((new_handle, events))
}

pub async fn handle_exit(handle: &SessionHandle, turn_running: bool) {
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    if session_is_empty(handle).await {
        let _ = handle.delete().await;
    }
    handle.send(SessionCommand::Shutdown);
}

pub(crate) async fn session_is_empty(handle: &SessionHandle) -> bool {
    handle
        .items()
        .await
        .ok()
        .is_some_and(|items| chat::conversation_is_unused(&items))
}

pub(crate) async fn wait_cancel_ack(handle: &SessionHandle) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: tx,
    });
    let _ = rx.await;
}

pub(crate) fn request_cancel(handle: &SessionHandle, cancel_wait: &mut Option<CancelWait>) {
    if let Some(wait) = cancel_wait.as_mut() {
        // /clear and /new must finish the in-flight quiet wait without splicing.
        // ack_clears_unconfirmed stays as the original wait set it.
        wait.restore = None;
        wait.exit_ack = true;
        return;
    }
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: tx,
    });
    *cancel_wait = Some(CancelWait {
        rx,
        restore: None,
        exit_ack: true,
        ack_clears_unconfirmed: false,
    });
}

pub(crate) fn remember_exit_after_cancel(after_cancel: &mut AfterCancel, code: i32) {
    if !matches!(after_cancel, AfterCancel::Delete) {
        *after_cancel = AfterCancel::Exit(code);
    }
}

pub(crate) async fn apply_after_cancel(
    after_cancel: &mut AfterCancel,
    handle: &SessionHandle,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
) -> Option<i32> {
    match std::mem::take(after_cancel) {
        AfterCancel::None => None,
        AfterCancel::Exit(code) => {
            handle_exit(handle, false).await;
            Some(code)
        }
        AfterCancel::Delete => {
            start_delete(handle, delete_rx);
            None
        }
    }
}

pub(crate) fn apply_replaced_session_to_view(
    view: &mut dyn SessionView,
    queue: &PromptQueueView,
    items: &[ConversationItem],
) {
    view.set_queue(queue);
    view.set_permission_ask(None);
    let _ = view.overlay(OverlayCommand::CloseAll);
    view.clear_todos();
    view.replace_items(items);
    view.reset_usage();
    view.set_ui_operation(None);
    view.set_session_replace_pending(false);
}

pub(crate) fn start_rewind(
    handle: &SessionHandle,
    target: Option<u64>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    *rewind_rx = Some(rx);
}

pub(crate) fn start_delete(
    handle: &SessionHandle,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Delete { respond_to: tx });
    *delete_rx = Some(rx);
}
