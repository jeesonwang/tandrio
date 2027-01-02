use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use mcp::McpServerInfo;
use protocol::ConversationItem;
use shell::{
    sampler_config_from_route, AgentHost, DeleteError, HostError, RestoredQueueItem,
    SessionCommand, SessionEventReceiver, SessionHandle, SessionWiring,
};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Duration};
use tools::{AgentSnapshot, AgentStatus};

use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::question_ui::QuestionAsk;
use crate::tui::skill_slash_entries;
use crate::ui::{
    InputEvent, OverlayCommand, OverlayKind, PromptQueueView, QuestionCardSnapshot, SessionView,
};

use super::overlay_build::session_operation_error;
use super::restore::{plan_restore, RestoreApply, RestoreCapture};
use super::runtime::{AfterCancel, CancelWait, RouteMemory, RouteReceipt, SessionRuntime};
use super::UiOperation;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionOpenTarget {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) resume_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewWorktreeSpec {
    pub(crate) source_cwd: PathBuf,
    pub(crate) session_path: PathBuf,
    pub(crate) clone_deps: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PostReplaceAction {
    None,
    Forked {
        source_id: String,
        source_cwd: PathBuf,
        title: Option<String>,
        into_worktree: bool,
        source_dirty: bool,
    },
    NewWorktree {
        source_cwd: PathBuf,
        source_dirty: bool,
    },
}

pub(crate) const PREFERENCE_SAVED: &str = "✓ Preference saved · /settings";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionReplaceRequest {
    pub(crate) remember: Option<crate::WorktreePreference>,
    pub(crate) operation: UiOperation,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) resume_path: Option<PathBuf>,
    pub(crate) abandon_path: Option<PathBuf>,
    pub(crate) create_worktree: Option<NewWorktreeSpec>,
    pub(crate) post_replace: PostReplaceAction,
}

pub(crate) enum SessionReplacePhase {
    WaitingForOperation(SessionReplaceRequest),
    Cancelling(SessionReplaceRequest),
    Creating {
        request: SessionReplaceRequest,
        future: SessionCreateFuture,
    },
}

pub(crate) type SessionCreateFuture =
    Pin<Box<dyn Future<Output = Result<PreparedSession, String>> + Send>>;
pub(crate) type SessionFactory =
    Arc<dyn Fn(SessionOpenTarget) -> SessionCreateFuture + Send + Sync>;

pub(crate) struct UninstalledHandleGuard {
    handle: Option<SessionHandle>,
    runtime: Option<tokio::runtime::Handle>,
}

impl UninstalledHandleGuard {
    pub(crate) fn capture(handle: SessionHandle) -> Self {
        Self {
            handle: Some(handle),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    pub(crate) fn take(&mut self) -> Option<SessionHandle> {
        self.handle.take()
    }

    pub(crate) async fn discard(&mut self) {
        if let Some(handle) = self.handle.take() {
            shutdown_uninstalled_session(&handle).await;
        }
    }

    #[cfg(test)]
    pub(crate) fn handle_ref(&self) -> Option<&SessionHandle> {
        self.handle.as_ref()
    }
}

impl Drop for UninstalledHandleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            if let Some(runtime) = &self.runtime {
                runtime.spawn(async move { shutdown_uninstalled_session(&handle).await });
            } else {
                handle.send(SessionCommand::Shutdown);
            }
        }
    }
}

async fn shutdown_uninstalled_session(handle: &SessionHandle) {
    for warning in retire_session_with_warnings(handle).await {
        tracing::warn!(session = %handle.session_id(), %warning, "discarded session cleanup failed");
    }
}

pub(crate) struct PreparedSession {
    pub(crate) guard: UninstalledHandleGuard,
    pub(crate) events: SessionEventReceiver,
    pub(crate) items: chat::HistorySnapshot,
    pub(crate) worktree_root: Option<PathBuf>,
    pub(crate) worktree_warnings: Vec<String>,
}

impl PreparedSession {
    pub(crate) async fn from_handle(handle: SessionHandle) -> Result<Self, String> {
        let mut guard = UninstalledHandleGuard::capture(handle);
        let result = async {
            let handle = guard.handle.as_ref().ok_or("replacement handle missing")?;
            let events = handle.subscribe().map_err(|err| format!("{err:?}"))?;
            let items = handle.items().await?;
            Ok((events, items))
        }
        .await;
        match result {
            Ok((events, items)) => Ok(Self {
                guard,
                events,
                items,
                worktree_root: None,
                worktree_warnings: Vec::new(),
            }),
            Err(err) => {
                guard.discard().await;
                Err(err)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplaceBusy {
    pub(crate) queue: bool,
    pub(crate) compact: bool,
    pub(crate) rewind: bool,
    pub(crate) model_switch: bool,
}

impl ReplaceBusy {
    fn from_state(
        queue: &PromptQueueView,
        compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
        rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
        route_receipt: &Option<RouteReceipt>,
    ) -> Self {
        Self {
            queue: queue.busy(),
            compact: compact_rx.is_some(),
            rewind: rewind_rx.is_some(),
            model_switch: route_receipt.is_some(),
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
    } else if busy.queue || busy.compact || busy.model_switch {
        SessionReplacePhase::Cancelling(request)
    } else {
        enter_creating(request, factory)
    }
}

pub(crate) fn enter_creating(
    request: SessionReplaceRequest,
    factory: &SessionFactory,
) -> SessionReplacePhase {
    let future = if let Some(spec) = request.create_worktree.clone() {
        Box::pin(execute_new_worktree_replace(spec, factory.clone()))
    } else {
        factory(SessionOpenTarget {
            cwd: request.cwd.clone(),
            resume_path: request.resume_path.clone(),
        })
    };
    SessionReplacePhase::Creating { request, future }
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
            view.set_ui_operation(Some(request.operation.clone()));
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
    route_receipt: &Option<RouteReceipt>,
) -> bool {
    queue.busy() || compact_rx.is_some() || route_receipt.is_some()
}

pub(crate) fn ctrl_c_work_outstanding(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    route_receipt: &Option<RouteReceipt>,
    has_ask: bool,
    extension_busy: bool,
) -> bool {
    queue.running_prompt_id.is_some()
        || compact_rx.is_some()
        || route_receipt.is_some()
        || has_ask
        || extension_busy
}

pub(crate) fn handle_ctrl_c(
    handle: &SessionHandle,
    cancel_wait: &mut Option<CancelWait>,
    work_outstanding: bool,
    drop_queue: bool,
    quiet_drop: bool,
    restore: Option<RestoreCapture>,
) {
    debug_assert!(cancel_wait.is_none());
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
            ack_clears_unconfirmed: drop_queue || quiet_drop,
        });
    }
}

pub(crate) fn apply_restore_rows(
    view: &mut dyn SessionView,
    capture: Option<RestoreCapture>,
    rows: &[RestoredQueueItem],
) {
    if let Some(capture) = capture {
        let current = view.root_input_draft();
        match plan_restore(&current, &capture, rows) {
            Ok(RestoreApply::Keep) => {}
            Ok(RestoreApply::Replace(draft)) => view.restore_root_input_draft(draft),
            Err(message) => session_operation_error(view, message),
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
    delete_rx: &Option<oneshot::Receiver<Result<(), DeleteError>>>,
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
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    route_receipt: &Option<RouteReceipt>,
    cancel_wait: &mut Option<CancelWait>,
    replace_phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    view: &mut dyn SessionView,
) {
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Mcps));
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Skills));
    let busy = ReplaceBusy::from_state(queue, compact_rx, rewind_rx, route_receipt);
    if (busy.queue || busy.compact || busy.model_switch) && !busy.rewind {
        request_cancel(handle, cancel_wait, CancelPurpose::Replace);
    }
    let phase = start_session_replace(request, busy, factory);
    apply_replace_phase_to_view(&phase, view);
    *replace_phase = Some(phase);
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn install_prepared_session(
    handle: &mut SessionHandle,
    events: &mut SessionEventReceiver,
    asks_rx: &mut mpsc::UnboundedReceiver<PermissionAsk>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_wait: &mut Option<CancelWait>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<crate::session_ui::runtime::RewindOperation>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    mcp_cache: &mut Vec<McpServerInfo>,
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skill_toggle_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &mut Vec<SkillInfo>,
    reload_rx: &mut Option<oneshot::Receiver<Result<String, String>>>,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), DeleteError>>>,
    route_receipt: &mut Option<RouteReceipt>,
    route_input_queue: &mut VecDeque<InputEvent>,
    replaying_route_inputs: &mut bool,
    route_input_replay_cancelled: &mut bool,
    pending_line: &mut Option<String>,
    pending_rewind: &mut Option<u64>,
    after_cancel: &mut AfterCancel,
    view: &mut dyn SessionView,
    mut prepared: PreparedSession,
    branch: Option<&str>,
) {
    let shutdown_warnings = retire_session_with_warnings(handle).await;
    let Some(new_handle) = prepared.guard.take() else {
        session_operation_error(view, "replacement handle missing");
        clear_replace_ui(view);
        return;
    };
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
    *reload_rx = None;
    *delete_rx = None;
    *route_receipt = None;
    route_input_queue.clear();
    *replaying_route_inputs = false;
    *route_input_replay_cancelled = false;
    *pending_line = None;
    *pending_rewind = None;
    *after_cancel = AfterCancel::None;
    while asks_rx.try_recv().is_ok() {}
    apply_replaced_session_to_view(view, queue, &prepared.items);
    view.bind_subagent_reader(handle.agent_control());
    match handle.agent_snapshots().await {
        Ok(mut rows) => {
            rows.retain(|row| row.canonical_path != "/root");
            view.set_subagents(&rows);
        }
        Err(_) => session_operation_error(
            view,
            "subagent list unavailable. Retry after the current turn.",
        ),
    }
    for warning in shutdown_warnings {
        session_operation_error(view, &warning);
    }
    view.set_header(branch, &handle.cwd());
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
    bind_view_session_images(view, handle);
    view.set_prompt_history_directory(handle.session_path().parent());
    view.set_running_tasks(&handle.running_tasks());
}

pub(crate) fn bind_view_session_images(view: &mut dyn SessionView, handle: &SessionHandle) {
    view.set_session_image_store(&handle.session_id(), handle.image_store());
}

pub(crate) fn retarget_wiring_policy(
    wiring: &mut SessionWiring,
    default_cwd: &Path,
    target_cwd: &Path,
    raw_writable_roots: &[PathBuf],
) -> Result<(), String> {
    if target_cwd != default_cwd {
        wiring.workspace_config_mut().policy.writable_roots =
            crate::config::resolve_writable_roots(target_cwd, raw_writable_roots)
                .map_err(|err| err.to_string())?;
    }
    Ok(())
}

pub(crate) fn host_session_factory(
    cwd: PathBuf,
    memory: RouteMemory,
    permission: Arc<InteractivePermission>,
    max_turns: Option<u32>,
    wiring: SessionWiring,
    live: Arc<AtomicU8>,
    raw_writable_roots: Vec<PathBuf>,
) -> SessionFactory {
    Arc::new(move |target| {
        let default_cwd = cwd.clone();
        let target_cwd = target.cwd.unwrap_or_else(|| default_cwd.clone());
        let resume_path = target.resume_path;
        let memory = memory.clone();
        let permission = permission.clone();
        let wiring = wiring.clone();
        let live = live.clone();
        let raw_writable_roots = raw_writable_roots.clone();
        Box::pin(async move {
            let resume = resume_path.is_some();
            let mut config = memory.configuration_for_call(resume);
            let percent = live.load(Ordering::SeqCst);
            config.chosen.endpoint.command_cwd = Some(target_cwd.clone());
            config.startup.endpoint.command_cwd = Some(target_cwd.clone());
            for route in &mut config.routes {
                route.endpoint.command_cwd = Some(target_cwd.clone());
            }
            let sampler = sampler_config_from_route(&config.chosen, percent)?;
            let mut wiring = wiring;
            retarget_wiring_policy(&mut wiring, &default_cwd, &target_cwd, &raw_writable_roots)?;
            {
                let routing = wiring.routing_mut();
                routing.routes = config.routes.clone();
                routing.default_thinking_level = config.default_thinking_level;
                routing.startup_route = Some(config.startup);
                routing.live_route = Some(memory.live.clone());
                routing.active_route = Some(config.chosen);
            }
            wiring = wiring
                .with_subagent_origins(config.origins)
                .with_small_model(memory.small_model())
                .with_permission_mode(shell::PermissionMode::Default);
            let handle = AgentHost::new_session_with_max_turns(
                target_cwd,
                sampler,
                permission.scoped_for_session(),
                resume_path,
                max_turns,
                wiring,
            )
            .await
            .map_err(|err| match err {
                HostError::ResumeWriterActive => {
                    "Session is in use. Close it before resuming.".into()
                }
                other => other.to_string(),
            })?;
            let mut prepared = PreparedSession::from_handle(handle).await?;
            let bind_active = resume.then(|| {
                let recorded = prepared.items.iter().rev().find_map(|item| match item {
                    ConversationItem::Route(route) => Some(route),
                    _ => None,
                });
                if recorded.is_some_and(|recorded| {
                    config.routes.iter().any(|route| {
                        route.route_name == recorded.provider && route.model_id == recorded.model
                    })
                }) {
                    shell::session::RouteOriginBinding::Catalog
                } else {
                    shell::session::RouteOriginBinding::Startup
                }
            });
            let routes = prepared
                .guard
                .handle
                .as_ref()
                .ok_or_else(|| "replacement handle missing".to_string())?
                .replace_routes_with_provider_origins(
                    config.routes,
                    config.default_thinking_level,
                    memory.route_catalog_origins(
                        config.catalog_provider_origins,
                        bind_active,
                        config.prompt_cache_enabled,
                    ),
                )
                .await;
            if let Err(err) = routes {
                prepared.guard.discard().await;
                return Err(err);
            }
            Ok(prepared)
        })
    })
}

pub(crate) fn session_busy(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<crate::session_ui::runtime::RewindOperation>,
    route_receipt: &Option<RouteReceipt>,
) -> bool {
    queue.busy() || compact_rx.is_some() || rewind_rx.is_some() || route_receipt.is_some()
}

pub(crate) fn reject_compact_message(compact_running: bool) -> &'static str {
    if compact_running {
        "compact is already running. Wait for it to finish and try again."
    } else {
        "a turn or queued prompt is already pending. Wait for it to finish and try again."
    }
}

pub(crate) fn reject_rewind_message(rewind_running: bool) -> &'static str {
    if rewind_running {
        "rewind is already running. Wait for it to finish and try again."
    } else {
        "a turn or queued prompt is already pending. Wait for it to finish and try again."
    }
}

pub(crate) fn has_active_background_tasks(handle: &SessionHandle) -> bool {
    handle.tasks().is_some_and(|tasks| tasks.has_active_tasks())
}

pub(crate) fn reject_fork_message(
    compact_running: bool,
    rewind_running: bool,
    model_switch_running: bool,
    tasks_busy: bool,
) -> &'static str {
    if rewind_running {
        "cannot fork while rewind is running. Wait for it to finish and try again."
    } else if model_switch_running {
        "cannot fork while model switch is in progress. Wait for it to finish and try again."
    } else if compact_running {
        "cannot fork while compact is running. Wait for it to finish and try again."
    } else if tasks_busy {
        "cannot fork while background tasks are running. Wait for it to finish and try again."
    } else {
        "cannot fork while a turn or queued prompt is pending. Wait for it to finish and try again."
    }
}

pub(crate) fn tandrio_dir_for_session_path(path: &Path) -> Result<PathBuf, String> {
    let hash_dir = path
        .parent()
        .ok_or_else(|| "session storage layout unavailable. Open a saved session in the Tandrio sessions directory.".to_string())?;
    let sessions_dir = hash_dir
        .parent()
        .ok_or_else(|| "session storage layout unavailable. Open a saved session in the Tandrio sessions directory.".to_string())?;
    let tandrio_dir = sessions_dir
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| "session storage layout unavailable. Open a saved session in the Tandrio sessions directory.".to_string())?;
    if sessions_dir.file_name().and_then(|s| s.to_str()) != Some("sessions") {
        return Err("session storage layout unavailable. Open a saved session in the Tandrio sessions directory.".to_string());
    }
    Ok(tandrio_dir.to_path_buf())
}

pub(crate) fn format_retained_worktree_error(err: &str, path: &Path) -> String {
    let display = path.display().to_string();
    let quoted = crate::worktree::shell_quote_path(path);
    format!("{err} (worktree retained at {display}; remove with `git worktree remove {quoted}`)")
}

pub(crate) fn derive_auto_fork_title(items: &[ConversationItem]) -> Option<(String, bool)> {
    const FORK_SUFFIX: &str = " (fork)";
    let mut last_meta: Option<(Option<String>, bool)> = None;
    for item in items {
        if let ConversationItem::SessionMeta(meta) = item {
            if !meta.is_creation_source_only() {
                let clean = meta
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .map(|title| {
                        title
                            .chars()
                            .take(chat::SESSION_PREVIEW_TITLE_CHARS)
                            .collect::<String>()
                    });
                last_meta = Some((clean, meta.manual));
            }
        }
    }
    let (base, manual) = match last_meta {
        Some((Some(title), manual)) => (title, manual),
        _ => (
            super::overlay_build::first_user_title_from_items(items)?,
            false,
        ),
    };
    if base.ends_with(FORK_SUFFIX) {
        return None;
    }
    let max_base_chars =
        chat::SESSION_PREVIEW_TITLE_CHARS.saturating_sub(FORK_SUFFIX.chars().count());
    let truncated: String = base.chars().take(max_base_chars).collect();
    let trimmed = truncated.trim_end();
    let title = if trimmed.is_empty() {
        "fork".to_string()
    } else {
        format!("{trimmed}{FORK_SUFFIX}")
    };
    Some((title, manual))
}

struct WorktreeRollbackGuard(Option<crate::worktree::CreatedWorktree>);

impl WorktreeRollbackGuard {
    fn take(&mut self) -> Option<crate::worktree::CreatedWorktree> {
        self.0.take()
    }

    async fn rollback_async(&mut self) -> Result<(), String> {
        if let Some(created) = self.0.take() {
            return tokio::task::spawn_blocking(move || {
                crate::worktree::remove_worktree(&created.source_root, &created.root)
            })
            .await
            .map_err(|err| format!("worktree rollback task failed: {err}"))?;
        }
        Ok(())
    }
}

impl Drop for WorktreeRollbackGuard {
    fn drop(&mut self) {
        if let Some(created) = self.0.take() {
            let _ = crate::worktree::remove_worktree(&created.source_root, &created.root);
        }
    }
}

async fn rollback_with_context(guard: &mut WorktreeRollbackGuard, err: String) -> String {
    match guard.rollback_async().await {
        Ok(()) => err,
        Err(cleanup_err) => format!("{err} (worktree cleanup unconfirmed: {cleanup_err})"),
    }
}

#[cfg(test)]
async fn finalize_fork_with_worktree<F, Fut>(
    created_guard: WorktreeRollbackGuard,
    src_cwd: PathBuf,
    layout: chat::SessionStorageLayout,
    worktree_factory: SessionFactory,
    run_fork: F,
) -> Result<PreparedSession, String>
where
    F: FnOnce(chat::SessionTransactions, chat::SessionDescriptor) -> Fut,
    Fut: Future<Output = Result<chat::ForkedSession, shell::ForkHistoryError>> + Send + 'static,
{
    finalize_fork_with_worktree_transactions(
        created_guard,
        src_cwd,
        chat::SessionTransactions::new(layout),
        worktree_factory,
        run_fork,
    )
    .await
}

async fn finalize_fork_with_worktree_transactions<F, Fut>(
    mut created_guard: WorktreeRollbackGuard,
    src_cwd: PathBuf,
    transactions: chat::SessionTransactions,
    worktree_factory: SessionFactory,
    run_fork: F,
) -> Result<PreparedSession, String>
where
    F: FnOnce(chat::SessionTransactions, chat::SessionDescriptor) -> Fut,
    Fut: Future<Output = Result<chat::ForkedSession, shell::ForkHistoryError>> + Send + 'static,
{
    let target_cwd = created_guard
        .0
        .as_ref()
        .map(|wt| wt.cwd.clone())
        .unwrap_or(src_cwd);
    let canonical_cwd = match tokio::fs::canonicalize(&target_cwd).await {
        Ok(path) => path,
        Err(err) => {
            return Err(rollback_with_context(
                &mut created_guard,
                format!("cannot resolve target cwd: {err}. Check that the directory exists and is accessible."),
            )
            .await);
        }
    };
    let workspace = match protocol::WorkspaceIdentity::new(
        "native".into(),
        canonical_cwd.clone(),
        Vec::new(),
    ) {
        Ok(workspace) => workspace,
        Err(err) => {
            return Err(rollback_with_context(&mut created_guard, err.to_string()).await);
        }
    };

    let target = chat::SessionTransactions::target(workspace);
    // Transfer rollback ownership to a detached task that can still observe the
    // transaction outcome if the UI exits and drops this future in flight.
    let pending_wt = created_guard.take();
    let fork_fut = run_fork(transactions, target);
    let (result_tx, result_rx) = oneshot::channel();
    tokio::spawn(async move {
        let outcome = match fork_fut.await {
            Ok(forked) => Ok((forked, pending_wt)),
            Err(err) => {
                if err.confirmed_unpublished {
                    let msg = match pending_wt {
                        Some(wt) => {
                            match tokio::task::spawn_blocking(move || {
                                crate::worktree::remove_worktree(&wt.source_root, &wt.root)
                            })
                            .await
                            {
                                Ok(Ok(())) => err.message,
                                Ok(Err(cleanup_err)) => {
                                    format!(
                                        "{} (worktree cleanup unconfirmed: {cleanup_err})",
                                        err.message
                                    )
                                }
                                Err(join_err) => {
                                    format!(
                                        "{} (worktree cleanup unconfirmed: worktree rollback task failed: {join_err})",
                                        err.message
                                    )
                                }
                            }
                        }
                        None => err.message,
                    };
                    Err(msg)
                } else if let Some(wt) = pending_wt {
                    Err(format_retained_worktree_error(&err.message, &wt.root))
                } else {
                    Err(err.message)
                }
            }
        };
        let _ = result_tx.send(outcome);
    });
    let (forked, committed_wt) = result_rx
        .await
        .map_err(|_| "fork transaction task ended unexpectedly".to_string())??;

    if let Err(err) = shell::initialize_empty_changes_ledger(
        forked.id.clone(),
        canonical_cwd.clone(),
        forked.path.clone(),
    )
    .await
    {
        if let Some(wt) = committed_wt {
            return Err(format_retained_worktree_error(&err, &wt.root));
        }
        return Err(err);
    }

    match worktree_factory(SessionOpenTarget {
        cwd: Some(canonical_cwd),
        resume_path: Some(forked.path),
    })
    .await
    {
        Ok(mut prepared) => {
            if let Some(wt) = committed_wt {
                prepared.worktree_root = Some(wt.root);
                prepared.worktree_warnings = wt.setup.warnings;
            }
            Ok(prepared)
        }
        Err(err) => {
            if let Some(wt) = committed_wt {
                return Err(format_retained_worktree_error(&err, &wt.root));
            }
            Err(err)
        }
    }
}

async fn execute_new_worktree_replace(
    spec: NewWorktreeSpec,
    factory: SessionFactory,
) -> Result<PreparedSession, String> {
    let tandrio_dir = tandrio_dir_for_session_path(&spec.session_path)?;
    let wt_base = tandrio_dir.join("worktrees");
    let wt_cwd = spec.source_cwd;
    let clone_deps = spec.clone_deps;
    let mut created_guard = tokio::task::spawn_blocking(move || {
        crate::worktree::create_detached_worktree_with_options(&wt_base, &wt_cwd, clone_deps)
            .map(|wt| WorktreeRollbackGuard(Some(wt)))
    })
    .await
    .map_err(|err| {
        format!("worktree task failed: {err}. Check git worktree list before retrying.")
    })??;

    let target_cwd = created_guard
        .0
        .as_ref()
        .map(|wt| wt.cwd.clone())
        .ok_or_else(|| "created worktree missing".to_string())?;
    let canonical_cwd = match tokio::fs::canonicalize(&target_cwd).await {
        Ok(path) => path,
        Err(err) => {
            return Err(rollback_with_context(
                &mut created_guard,
                format!("cannot resolve target cwd: {err}. Check that the directory exists and is accessible."),
            )
            .await);
        }
    };

    match factory(SessionOpenTarget {
        cwd: Some(canonical_cwd),
        resume_path: None,
    })
    .await
    {
        Ok(mut prepared) => {
            if let Some(wt) = created_guard.take() {
                prepared.worktree_root = Some(wt.root);
                prepared.worktree_warnings = wt.setup.warnings;
            }
            Ok(prepared)
        }
        Err(err) => Err(rollback_with_context(&mut created_guard, err).await),
    }
}

async fn execute_fork_replace(
    src_cwd: PathBuf,
    session_path: PathBuf,
    fork_handle: shell::ForkHandle,
    worktree: bool,
    clone_deps: bool,
    factory: SessionFactory,
) -> Result<PreparedSession, String> {
    let tandrio_dir = tandrio_dir_for_session_path(&session_path)?;
    let created_guard = if worktree {
        let wt_base = tandrio_dir.join("worktrees");
        let wt_cwd = src_cwd.clone();
        tokio::task::spawn_blocking(move || {
            crate::worktree::create_detached_worktree_with_options(&wt_base, &wt_cwd, clone_deps)
                .map(|wt| WorktreeRollbackGuard(Some(wt)))
        })
        .await
        .map_err(|err| {
            format!("worktree task failed: {err}. Check git worktree list before retrying.")
        })??
    } else {
        WorktreeRollbackGuard(None)
    };

    finalize_fork_with_worktree_transactions(
        created_guard,
        src_cwd,
        chat::SessionTransactions::new_in_tandrio_dir(tandrio_dir),
        factory,
        |transactions, target| {
            fork_handle.fork_history_detailed_with_source(
                transactions,
                target,
                Some(protocol::SessionCreationSource::Interactive),
            )
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_fork_replace(
    handle: &SessionHandle,
    worktree: bool,
    clone_deps: bool,
    source_dirty: bool,
    title: Option<String>,
    factory: &SessionFactory,
    replace_phase: &mut Option<SessionReplacePhase>,
    view: &mut dyn SessionView,
) {
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Mcps));
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Skills));
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Fork));
    let fork_handle = match handle.fork_handle() {
        Ok(fork_handle) => fork_handle,
        Err(err) => {
            session_operation_error(view, &err);
            return;
        }
    };
    let request = SessionReplaceRequest {
        remember: None,
        operation: UiOperation::Forking,
        cwd: None,
        resume_path: None,
        abandon_path: None,
        create_worktree: None,
        post_replace: PostReplaceAction::Forked {
            source_id: handle.session_id(),
            source_cwd: handle.cwd(),
            title,
            into_worktree: worktree,
            source_dirty,
        },
    };
    let future = Box::pin(execute_fork_replace(
        handle.cwd(),
        handle.session_path(),
        fork_handle,
        worktree,
        clone_deps,
        factory.clone(),
    ));
    let phase = SessionReplacePhase::Creating { request, future };
    apply_replace_phase_to_view(&phase, view);
    *replace_phase = Some(phase);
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
    if turn_running && !wait_cancel_ack(handle).await {
        return Err("session cancellation was not confirmed".into());
    }
    let new_handle = create_new().await.map_err(|err| err.to_string())?;
    let mut guard = UninstalledHandleGuard::capture(new_handle);
    if let Err(err) = handle.shutdown_subagents().await {
        guard.discard().await;
        return Err(err.to_string());
    }
    let subscribed = guard
        .handle
        .as_ref()
        .ok_or_else(|| "replacement handle missing".to_string())?
        .subscribe()
        .map_err(|err| format!("{err:?}"));
    let events = match subscribed {
        Ok(events) => events,
        Err(err) => {
            guard.discard().await;
            return Err(err);
        }
    };
    for warning in retire_session_with_warnings(handle).await {
        eprintln!("{warning}");
    }
    let new_handle = guard
        .take()
        .ok_or_else(|| "replacement handle missing".to_string())?;
    Ok((new_handle, events))
}

pub async fn handle_exit(handle: &SessionHandle, turn_running: bool) {
    for warning in handle_exit_with_warnings(handle, turn_running).await {
        eprintln!("{warning}");
    }
}

pub(crate) async fn handle_exit_with_warnings(
    handle: &SessionHandle,
    turn_running: bool,
) -> Vec<String> {
    bounded_exit(handle, turn_running, true).await
}

// Reserve part of the UI's two seconds for retirement even if the current
// operation never acknowledges cancellation. Retirement owns its own worker.
async fn bounded_exit(
    handle: &SessionHandle,
    turn_running: bool,
    delete_empty: bool,
) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let shutdown = async {
        let acknowledged = !turn_running || CancelPurpose::Shutdown.wait_for_ack(handle).await;
        if delete_empty && acknowledged {
            // Give a timed-out Git process time to be reaped before runtime shutdown.
            return retire_or_delete_empty(handle, deadline - Duration::from_millis(150)).await;
        }
        let mut warnings = retire_session_with_warnings(handle).await;
        if !acknowledged {
            warnings.push("session cancellation was not confirmed".into());
        }
        warnings
    };
    // A blocked actor cannot reach its own background task shutdown. Give it
    // the first second, then signal the registry directly within the same deadline.
    tokio::time::timeout_at(deadline, async {
        tokio::pin!(shutdown);
        if let Some(tasks) = handle.tasks() {
            tokio::select! {
                warnings = &mut shutdown => return warnings,
                _ = async {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    tasks.shutdown_all_bounded(Duration::from_secs(1)).await
                } => {}
            }
        }
        shutdown.await
    })
    .await
    .unwrap_or_else(|_| {
        format_tree_cleanup_warnings(&tools::TreeCleanupReport {
            timed_out: true,
            ..Default::default()
        })
    })
}

async fn retire_or_delete_empty(
    handle: &SessionHandle,
    deadline: tokio::time::Instant,
) -> Vec<String> {
    if session_is_empty(handle).await {
        let deleted_path = handle.session_path();
        let deleted_cwd = handle.cwd();
        match handle.delete_detailed().await {
            Ok(()) => {
                let mut warnings = retire_session_with_warnings(handle).await;
                // An empty session that is auto-deleted on exit is still a deletion:
                // reclaim its managed worktree under the same safety rules.
                match tokio::task::spawn_blocking(move || {
                    crate::worktree::cleanup_on_exit(&deleted_path, &deleted_cwd, deadline)
                })
                .await
                {
                    Ok(outcome) => warnings.extend(
                        crate::worktree::format_managed_worktree_cleanup_warning(&outcome),
                    ),
                    Err(error) => warnings.push(format!("worktree cleanup failed: {error}")),
                }
                return warnings;
            }
            Err(err) => {
                let delete_warning = if err.message.starts_with("session delete failed:") {
                    err.message
                } else {
                    format!("session delete failed: {}", err.message)
                };
                let mut warnings = vec![delete_warning];
                warnings.extend(retire_session_with_warnings(handle).await);
                return warnings;
            }
        }
    }
    retire_session_with_warnings(handle).await
}

/// Apply managed-worktree cleanup for a session that was just deleted and
/// return a user-facing warning when the worktree had to be retained.
pub(crate) async fn cleanup_worktree_after_session_delete(
    session_path: PathBuf,
    cwd: PathBuf,
) -> Option<String> {
    let outcome = tokio::task::spawn_blocking(move || {
        crate::worktree::cleanup_managed_worktree_for_deleted_session(&session_path, &cwd)
    })
    .await
    .ok()?;
    crate::worktree::format_managed_worktree_cleanup_warning(&outcome)
}

pub(crate) async fn shutdown_exit_with_warnings(
    handle: &SessionHandle,
    turn_running: bool,
) -> Vec<String> {
    bounded_exit(handle, turn_running, false).await
}

async fn retire_session_with_warnings(handle: &SessionHandle) -> Vec<String> {
    match handle.retire().await {
        Ok(report) => format_tree_cleanup_warnings(&report),
        Err(error) => vec![format!("session shutdown failed: {error}")],
    }
}

fn format_tree_cleanup_warnings(report: &tools::TreeCleanupReport) -> Vec<String> {
    let mut warnings = Vec::new();
    if !report.unconfirmed_agent_paths.is_empty() {
        warnings.push(format!(
            "subagent cleanup unconfirmed: {}",
            report.unconfirmed_agent_paths.join(", ")
        ));
    }
    if !report.cleanup_unconfirmed_task_ids.is_empty() {
        warnings.push(format!(
            "background task cleanup unconfirmed: {}",
            report.cleanup_unconfirmed_task_ids.join(", ")
        ));
    }
    if !report.errors.is_empty() {
        let detail = report
            .errors
            .iter()
            .map(|(path, err)| format!("{path}: {err}"))
            .collect::<Vec<_>>()
            .join("; ");
        warnings.push(format!("session shutdown failed: {detail}"));
    }
    if report.timed_out {
        warnings.push("session shutdown timed out. Check for running background tasks before restarting Tandrio.".to_string());
    }
    warnings
}

pub(crate) async fn session_is_empty(handle: &SessionHandle) -> bool {
    handle
        .items()
        .await
        .ok()
        .is_some_and(|items| chat::conversation_is_unused(&items))
}

pub(crate) enum CancelPurpose {
    Replace,
    Shutdown,
}

impl CancelPurpose {
    fn send(self, handle: &SessionHandle) -> oneshot::Receiver<Vec<RestoredQueueItem>> {
        let (respond_to, rx) = oneshot::channel();
        handle.send(match self {
            Self::Shutdown => SessionCommand::CancelForShutdown { respond_to },
            Self::Replace => SessionCommand::Cancel {
                drop_queue: true,
                quiet_drop: false,
                respond_to,
            },
        });
        rx
    }

    async fn wait_for_ack(self, handle: &SessionHandle) -> bool {
        matches!(
            timeout(Duration::from_secs(1), self.send(handle)).await,
            Ok(Ok(_))
        )
    }
}

pub(crate) async fn wait_cancel_ack(handle: &SessionHandle) -> bool {
    CancelPurpose::Replace.wait_for_ack(handle).await
}

pub(crate) fn request_cancel(
    handle: &SessionHandle,
    cancel_wait: &mut Option<CancelWait>,
    purpose: CancelPurpose,
) {
    if let Some(wait) = cancel_wait.as_mut() {
        // /clear and /new must finish the in-flight quiet wait without splicing.
        // ack_clears_unconfirmed stays as the original wait set it.
        wait.restore = None;
        wait.exit_ack = true;
        return;
    }
    *cancel_wait = Some(CancelWait {
        rx: purpose.send(handle),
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
    delete_rx: &mut Option<oneshot::Receiver<Result<(), DeleteError>>>,
    view: &mut dyn SessionView,
) -> Option<i32> {
    match std::mem::take(after_cancel) {
        AfterCancel::None => None,
        AfterCancel::Exit(code) => {
            let warnings = handle_exit_with_warnings(handle, false).await;
            view.add_exit_warnings(warnings);
            Some(code)
        }
        AfterCancel::Delete => {
            confirm_delete(handle, delete_rx, view).await;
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
    view.set_permission_card(None);
    view.set_question_card(None);
    view.set_subagents(&[]);
    view.set_running_tasks(&[]);
    view.bind_rail_tasks("", 0);
    let _ = view.overlay(OverlayCommand::CloseAll);
    view.clear_todos();
    view.replace_items(items);
    view.reset_usage();
    view.reset_for_session();
    view.set_ui_operation(None);
    view.set_session_replace_pending(false);
}

pub(crate) fn start_rewind(
    handle: &SessionHandle,
    target: Option<u64>,
    rewind_rx: &mut Option<crate::session_ui::runtime::RewindOperation>,
) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    *rewind_rx = Some(super::runtime::RewindOperation::Applying(rx));
}

pub(crate) async fn confirm_delete(
    handle: &SessionHandle,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), DeleteError>>>,
    _view: &mut dyn SessionView,
) {
    *delete_rx = Some(handle.spawn_delete());
}

pub(crate) fn permission_grant_label(
    grant: Option<&tools::PermissionGrant>,
    cwd: &Path,
) -> Option<String> {
    let grant = grant?;
    match grant {
        tools::PermissionGrant::Path { tool, path } => {
            let norm_cwd = tools::normalize_path(cwd.to_path_buf());
            if tool == "edit_file" {
                let display = tools::terminal_file_path(Some(&norm_cwd), path);
                return Some(format!("{tool} {display}"));
            }
            let display = tools::workspace_display_path(&norm_cwd, path);
            let display = tools::sanitize_display_text(&display);
            Some(format!("{tool} {display}"))
        }
        tools::PermissionGrant::Command { command }
        | tools::PermissionGrant::CommandInShell { command, .. } => {
            Some(tools::sanitize_display_text(command))
        }
        tools::PermissionGrant::McpTool { server, tool, .. } => Some(format!(
            "{} / {}",
            tools::sanitize_display_text(server),
            tools::sanitize_display_text(tool)
        )),
    }
}

pub(crate) fn permission_card_snapshot(
    ask: &PermissionAsk,
    cwd: &Path,
) -> crate::ui::PermissionCardSnapshot {
    let can_allow_session = ask.allows_reusable();
    crate::ui::PermissionCardSnapshot {
        prompt_id: ask.prompt_id,
        name: ask.display_name(),
        summary: ask.summary.clone(),
        preview: ask.preview.clone(),
        can_allow_session,
        can_guide: ask.has_active_turn(),
        grant_label: if can_allow_session {
            permission_grant_label(ask.grant.as_ref(), cwd)
        } else {
            None
        },
    }
}

pub(crate) fn show_queued_permission(
    view: &mut dyn SessionView,
    ask: Option<&PermissionAsk>,
    cwd: &Path,
) {
    match ask {
        Some(ask) => {
            let snapshot = permission_card_snapshot(ask, cwd);
            view.set_permission_card(Some(&snapshot));
        }
        None => view.set_permission_card(None),
    }
}

fn sync_pending_approval_count(rt: &SessionRuntime, view: &mut dyn SessionView) {
    if let Some(active) = rt.active_ask.as_ref().filter(|ask| !ask.reply.is_closed()) {
        let count = rt
            .queued_asks
            .iter()
            .filter(|ask| !ask.reply.is_closed())
            .count();
        view.set_pending_approval_count(active.prompt_id, count);
    }
}

pub(crate) fn queue_permission_ask(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
    ask: PermissionAsk,
) {
    if ask.reply.is_closed() {
        return;
    }
    if rt.active_ask.is_some() {
        rt.queued_asks.push_back(ask);
        sync_pending_approval_count(rt, view);
        return;
    }
    rt.set_guidance_editing_prompt(None);
    let cwd = rt.handle.cwd();
    show_queued_permission(view, Some(&ask), &cwd);
    rt.active_ask = Some(ask);
    sync_pending_approval_count(rt, view);
}

pub(crate) fn promote_permission_ask(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    rt.set_guidance_editing_prompt(None);
    drop_closed_queued(rt);
    let cwd = rt.handle.cwd();
    while let Some(next) = rt.queued_asks.pop_front() {
        if next.reply.is_closed() {
            continue;
        }
        show_queued_permission(view, Some(&next), &cwd);
        rt.active_ask = Some(next);
        sync_pending_approval_count(rt, view);
        return;
    }
    view.set_permission_card(None);
}

fn show_question_ask(view: &mut dyn SessionView, ask: Option<&QuestionAsk>) {
    match ask {
        Some(ask) => {
            let snapshot = QuestionCardSnapshot {
                prompt_id: ask.prompt_id,
                questions: ask.questions.clone(),
            };
            view.set_question_card(Some(&snapshot));
        }
        None => view.set_question_card(None),
    }
}

pub(crate) fn queue_question_ask(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
    ask: QuestionAsk,
) {
    if ask.is_closed() {
        return;
    }
    if rt.active_question.is_some() {
        rt.queued_questions.push_back(ask);
        return;
    }
    show_question_ask(view, Some(&ask));
    rt.active_question = Some(ask);
}

pub(crate) fn promote_question_ask(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    rt.queued_questions.retain(|ask| !ask.is_closed());
    while let Some(next) = rt.queued_questions.pop_front() {
        if next.is_closed() {
            continue;
        }
        show_question_ask(view, Some(&next));
        rt.active_question = Some(next);
        return;
    }
    view.set_question_card(None);
}

pub(crate) fn settle_idle_questions(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    let dropped_active = if rt
        .active_question
        .as_ref()
        .is_some_and(QuestionAsk::is_closed)
    {
        rt.active_question.take();
        true
    } else {
        false
    };
    rt.queued_questions.retain(|ask| !ask.is_closed());
    if rt.active_question.is_some() {
        return;
    }
    if !dropped_active && rt.queued_questions.is_empty() {
        return;
    }
    promote_question_ask(rt, view);
}

pub(crate) fn cancel_all_question_asks(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    if let Some(ask) = rt.active_question.take() {
        ask.cancel();
    }
    while let Some(ask) = rt.queued_questions.pop_front() {
        ask.cancel();
    }
    view.set_question_card(None);
}

pub(crate) fn settle_idle_permissions(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    let dropped_active = take_closed_active(rt);
    if rt.active_ask.is_some() {
        drop_closed_queued(rt);
        sync_pending_approval_count(rt, view);
        return;
    }
    if !dropped_active && rt.queued_asks.is_empty() {
        return;
    }
    promote_permission_ask(rt, view);
}

fn drop_matching_permission_asks(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
    matches: impl Fn(&PermissionAsk) -> bool,
) -> bool {
    let matches_active = rt.active_ask.as_ref().is_some_and(&matches);
    let mut dropped_active = false;
    if matches_active {
        if let Some(ask) = rt.active_ask.take() {
            ask.cancel();
            dropped_active = true;
        }
    }
    let mut kept = VecDeque::new();
    while let Some(ask) = rt.queued_asks.pop_front() {
        if matches(&ask) {
            ask.cancel();
        } else {
            kept.push_back(ask);
        }
    }
    rt.queued_asks = kept;
    if dropped_active {
        promote_permission_ask(rt, view);
    } else {
        sync_pending_approval_count(rt, view);
    }
    dropped_active
}

pub(crate) fn drop_root_permission_asks(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
) -> bool {
    drop_matching_permission_asks(rt, view, PermissionAsk::is_root_ask)
}

pub(crate) fn cancel_active_permission_ask(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
) -> bool {
    let Some(ask) = rt.active_ask.take() else {
        return false;
    };
    ask.cancel();
    promote_permission_ask(rt, view);
    true
}

#[cfg(test)]
pub(crate) fn drop_agent_permission_asks(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
    agent_id: &str,
) -> bool {
    drop_matching_permission_asks(rt, view, |ask| ask.matches_agent_key(agent_id))
}

pub(crate) fn drop_agent_permission_asks_for_session(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
    session_id: &str,
    agent_path: Option<&str>,
) -> bool {
    drop_matching_permission_asks(rt, view, |ask| ask.matches_session(session_id, agent_path))
}

pub(crate) fn permission_should_drop(status: AgentStatus, resident: bool) -> bool {
    !resident
        || matches!(
            status,
            AgentStatus::Interrupted
                | AgentStatus::Completed
                | AgentStatus::Errored
                | AgentStatus::Shutdown
        )
}

/// Drop permission asks only when the manager's current row says this agent
/// is no longer running. A stale terminal event must not cancel a newer segment.
pub(crate) fn current_agent_should_drop_permissions(
    rows: &[AgentSnapshot],
    agent_id: &str,
) -> bool {
    let Some(row) = rows
        .iter()
        .find(|row| row.canonical_path == agent_id || row.session_id == agent_id)
    else {
        return false;
    };
    permission_should_drop(row.status, row.resident)
}

fn take_closed_active(rt: &mut SessionRuntime) -> bool {
    let closed = match rt.active_ask.as_ref() {
        Some(ask) => ask.reply.is_closed(),
        None => false,
    };
    if closed {
        rt.active_ask = None;
    }
    closed
}

fn drop_closed_queued(rt: &mut SessionRuntime) {
    let mut kept = VecDeque::new();
    while let Some(ask) = rt.queued_asks.pop_front() {
        if !ask.reply.is_closed() {
            kept.push_back(ask);
        }
    }
    rt.queued_asks = kept;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU8;
    use std::sync::Arc;

    use protocol::ConversationItem;

    use super::format_tree_cleanup_warnings;
    use crate::permission_ui::InteractivePermission;

    #[test]
    fn edit_grant_labels_preserve_the_same_path_as_the_card() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let grant = tools::PermissionGrant::Path {
            tool: "edit_file".into(),
            path: cwd
                .join("report\u{200b}\r?.txt")
                .to_string_lossy()
                .into_owned(),
        };
        assert_eq!(
            super::permission_grant_label(Some(&grant), &cwd).as_deref(),
            Some(r"edit_file report\u{200b}\r\u{3f}.txt")
        );
    }

    #[test]
    fn format_tree_cleanup_warnings_keeps_timeout_alongside_unconfirmed_paths() {
        let report = tools::TreeCleanupReport {
            unconfirmed_agent_paths: vec!["/root/worker".to_string()],
            cleanup_unconfirmed_task_ids: vec!["task-9".to_string()],
            timed_out: true,
            errors: vec![("/root/worker".to_string(), "boom".to_string())],
        };
        let warnings = format_tree_cleanup_warnings(&report);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("subagent cleanup unconfirmed: /root/worker")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("background task cleanup unconfirmed: task-9")),
            "{warnings:?}"
        );
        assert!(warnings.iter().any(|w| w.contains("boom")), "{warnings:?}");
        assert!(
            warnings.iter().any(|w| w == "session shutdown timed out. Check for running background tasks before restarting Tandrio."),
            "{warnings:?}"
        );
    }

    #[test]
    fn retarget_wiring_policy_reresolves_relative_roots_against_new_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let old_cwd = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        let new_cwd = std::fs::canonicalize(dir.path()).unwrap().join("wt");
        let abs_extra = std::fs::canonicalize(dir.path()).unwrap().join("shared");
        std::fs::create_dir_all(old_cwd.join("sub")).unwrap();
        std::fs::create_dir_all(new_cwd.join("sub")).unwrap();
        std::fs::create_dir_all(&abs_extra).unwrap();

        let raw = vec![std::path::PathBuf::from("sub"), abs_extra.clone()];
        let mut wiring = shell::SessionWiring::new(protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        ));
        wiring.workspace_config_mut().policy.writable_roots =
            crate::config::resolve_writable_roots(&old_cwd, &raw).unwrap();

        super::retarget_wiring_policy(&mut wiring, &old_cwd, &new_cwd, &raw).unwrap();
        assert_eq!(
            wiring.workspace_config().policy.writable_roots,
            vec![new_cwd.join("sub"), abs_extra]
        );
    }

    #[test]
    fn format_retained_worktree_error_quotes_spaces_and_single_quotes() {
        let path = std::path::Path::new("/tmp/my work's tree/repo");
        let msg = super::format_retained_worktree_error("boom", path);
        assert_eq!(
            msg,
            "boom (worktree retained at /tmp/my work's tree/repo; remove with `git worktree remove '/tmp/my work'\\''s tree/repo'`)"
        );
    }

    #[tokio::test]
    async fn finalize_fork_retains_worktree_on_published_error_and_reports_unconfirmed_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let wt_root = root.join("wt-published");
        std::fs::create_dir_all(&wt_root).unwrap();

        let guard = super::WorktreeRollbackGuard(Some(crate::worktree::CreatedWorktree {
            root: wt_root.clone(),
            cwd: wt_root.clone(),
            source_root: root.join("missing-repo"),
            head_sha: "deadbeef".into(),
            setup: Default::default(),
        }));
        let factory: super::SessionFactory =
            std::sync::Arc::new(|_| Box::pin(async { Err("unused".to_string()) }));
        let err = super::finalize_fork_with_worktree(
            guard,
            root.clone(),
            chat::SessionStorageLayout { root: root.clone() },
            factory.clone(),
            |_, _| async {
                Err(shell::ForkHistoryError {
                    message: "fork committed; cleanup failed".into(),
                    published: true,
                    confirmed_unpublished: false,
                })
            },
        )
        .await
        .err()
        .expect("published error must propagate");
        assert!(err.contains("worktree retained at"), "{err}");
        assert!(wt_root.is_dir(), "published fork must retain worktree");

        let wt_unpub = root.join("wt-unpublished");
        std::fs::create_dir_all(&wt_unpub).unwrap();
        let unpub_guard = super::WorktreeRollbackGuard(Some(crate::worktree::CreatedWorktree {
            root: wt_unpub.clone(),
            cwd: wt_unpub.clone(),
            source_root: root.join("not-a-git-repo"),
            head_sha: "deadbeef".into(),
            setup: Default::default(),
        }));
        let err = super::finalize_fork_with_worktree(
            unpub_guard,
            root.clone(),
            chat::SessionStorageLayout { root },
            factory,
            |_, _| async {
                Err(shell::ForkHistoryError {
                    message: "prepublication failure".into(),
                    published: false,
                    confirmed_unpublished: true,
                })
            },
        )
        .await
        .err()
        .expect("unpublished error must propagate");
        assert!(
            err.contains("worktree cleanup unconfirmed:"),
            "expected unconfirmed cleanup warning: {err}"
        );
    }

    #[tokio::test]
    async fn finalize_fork_retains_worktree_when_ui_drops_future_before_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let layout = chat::SessionStorageLayout { root: root.clone() };
        let src_dir = root.join("src-repo");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_ws =
            protocol::WorkspaceIdentity::new("native".into(), src_dir.clone(), Vec::new()).unwrap();
        let src_session_dir = layout.session_dir(&src_ws).unwrap();
        std::fs::create_dir_all(&src_session_dir).unwrap();
        let src_id = uuid::Uuid::now_v7().to_string();
        let src_path = src_session_dir.join(format!("{src_id}.jsonl"));
        let env_ctx = format!(
            "<environment_context>\n  <cwd>{}</cwd>\n</environment_context>",
            src_dir.display()
        );
        let chat =
            chat::ChatStateHandle::spawn_with_environment(src_path, "sys".into(), Some(env_ctx))
                .await
                .unwrap();

        let wt_root = root.join("wt-inflight-drop");
        std::fs::create_dir_all(&wt_root).unwrap();
        let guard = super::WorktreeRollbackGuard(Some(crate::worktree::CreatedWorktree {
            root: wt_root.clone(),
            cwd: wt_root.clone(),
            source_root: root.join("missing-repo"),
            head_sha: "deadbeef".into(),
            setup: Default::default(),
        }));
        let factory: super::SessionFactory =
            std::sync::Arc::new(|_| Box::pin(async { Err("unused".to_string()) }));

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();

        let mut finalize_fut = Box::pin(super::finalize_fork_with_worktree(
            guard,
            src_dir,
            layout,
            factory,
            move |transactions, target| async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                let res = chat.fork_session(transactions, target).await.map_err(|e| {
                    shell::ForkHistoryError {
                        message: e.to_string(),
                        published: e.is_fork_published(),
                        confirmed_unpublished: e.is_fork_confirmed_unpublished(),
                    }
                });
                let _ = done_tx.send(res.as_ref().map(|_| ()).map_err(|e| e.message.clone()));
                res
            },
        ));

        // Drive finalize_fork_with_worktree until the background fork task is spawned and entered.
        tokio::select! {
            _ = &mut finalize_fut => panic!("finalize must wait on gated fork transaction"),
            res = entered_rx => res.unwrap(),
        }
        // Simulate UI EOF (`finish_session_loop` dropping the pending replace future)
        // before the actor receipt returns.
        drop(finalize_fut);

        // Let the actor publish the fork cleanly; worktree must NOT be deleted.
        let _ = release_tx.send(());
        done_rx
            .await
            .unwrap()
            .expect("fork_session should publish cleanly");
        tokio::task::yield_now().await;
        assert!(
            wt_root.is_dir(),
            "published fork must retain worktree even when UI future dropped before receipt"
        );
    }

    #[tokio::test]
    async fn finalize_fork_rolls_back_worktree_when_ui_drops_future_and_unpublished() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Test User"],
            vec!["config", "user.email", "test@example.com"],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        std::fs::write(repo.join("f.txt"), "hi\n").unwrap();
        for args in [vec!["add", "f.txt"], vec!["commit", "-m", "init"]] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success());
        }

        let wt_base = root.join("worktrees");
        let created = crate::worktree::create_detached_worktree(&wt_base, &repo).unwrap();
        let wt_root = created.root.clone();
        let guard = super::WorktreeRollbackGuard(Some(created));
        let factory: super::SessionFactory =
            std::sync::Arc::new(|_| Box::pin(async { Err("unused".to_string()) }));

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let mut finalize_fut = Box::pin(super::finalize_fork_with_worktree(
            guard,
            repo.clone(),
            chat::SessionStorageLayout { root },
            factory,
            move |_, _| async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Err(shell::ForkHistoryError {
                    message: "prepublication failure".into(),
                    published: false,
                    confirmed_unpublished: true,
                })
            },
        ));

        tokio::select! {
            _ = &mut finalize_fut => panic!("finalize must wait on gated fork transaction"),
            res = entered_rx => res.unwrap(),
        }
        drop(finalize_fut);

        let _ = release_tx.send(());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while wt_root.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !wt_root.exists(),
            "confirmed unpublished fork must still roll back detached worktree after UI drop"
        );
    }

    #[test]
    fn derive_auto_fork_title_appends_fork_without_duplicating_and_respects_limit() {
        assert_eq!(super::derive_auto_fork_title(&[]), None);

        let user_only = vec![ConversationItem::user("fix login race")];
        assert_eq!(
            super::derive_auto_fork_title(&user_only),
            Some(("fix login race (fork)".into(), false))
        );

        let manual = vec![
            ConversationItem::user("fix login race"),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Original Title".into()),
                manual: true,
                creation_source: None,
            }),
        ];
        assert_eq!(
            super::derive_auto_fork_title(&manual),
            Some(("Original Title (fork)".into(), true))
        );

        let already_forked = vec![
            ConversationItem::user("fix login race"),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Original Title (fork)".into()),
                manual: true,
                creation_source: None,
            }),
        ];
        assert_eq!(super::derive_auto_fork_title(&already_forked), None);

        let long_base = "a".repeat(chat::SESSION_PREVIEW_TITLE_CHARS + 10);
        let long_items = vec![ConversationItem::SessionMeta(protocol::SessionMetaItem {
            title: Some(long_base),
            manual: true,
            creation_source: None,
        })];
        let (title, manual_flag) = super::derive_auto_fork_title(&long_items).unwrap();
        assert!(manual_flag);
        assert!(title.ends_with(" (fork)"), "{title}");
        assert!(
            title.chars().count() <= chat::SESSION_PREVIEW_TITLE_CHARS,
            "len={} > max={}",
            title.chars().count(),
            chat::SESSION_PREVIEW_TITLE_CHARS
        );
    }

    #[tokio::test]
    async fn host_session_factory_updates_command_cwd_for_target_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let default_cwd = std::fs::canonicalize(dir.path()).unwrap().join("src-dir");
        let target_cwd = std::fs::canonicalize(dir.path()).unwrap().join("wt-dir");
        let storage_root = std::fs::canonicalize(dir.path()).unwrap().join("storage");
        std::fs::create_dir_all(&default_cwd).unwrap();
        std::fs::create_dir_all(&target_cwd).unwrap();

        let mut sampler = crate::session_ui_tests::test_sampler_config();
        sampler.command_cwd = Some(default_cwd.clone());
        let mut wiring = crate::session_ui_tests::test_wiring()
            .with_storage(chat::SessionStorageLayout { root: storage_root });
        let memory = super::RouteMemory::install(&mut wiring, &sampler);
        let original_startup_cmd_cwd = memory.startup.endpoint.command_cwd.clone();
        let live = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
        let (permission, _asks_rx) = InteractivePermission::pair();
        let factory = super::host_session_factory(
            default_cwd,
            memory.clone(),
            permission,
            None,
            wiring,
            live,
            Vec::new(),
        );

        let mut prepared = factory(super::SessionOpenTarget {
            cwd: Some(target_cwd.clone()),
            resume_path: None,
        })
        .await
        .expect("spawn target session");
        let handle = prepared.guard.handle_ref().unwrap();
        assert_eq!(handle.cwd(), target_cwd);
        assert_eq!(
            memory
                .live_config
                .lock()
                .unwrap()
                .as_ref()
                .expect("live config")
                .route
                .endpoint
                .command_cwd,
            Some(target_cwd)
        );
        assert_eq!(
            memory.live.lock().unwrap().endpoint.command_cwd,
            original_startup_cmd_cwd
        );
        assert_eq!(
            memory.startup.endpoint.command_cwd,
            original_startup_cmd_cwd
        );
        prepared.guard.discard().await;
    }

    #[test]
    fn tandrio_dir_for_session_path_accepts_custom_tandrio_home() {
        let custom = std::path::PathBuf::from("/tmp/my-custom-profile");
        let session = custom
            .join("sessions")
            .join("0123456789abcdef")
            .join("sess.jsonl");
        assert_eq!(
            super::tandrio_dir_for_session_path(&session).unwrap(),
            custom
        );
    }
}
