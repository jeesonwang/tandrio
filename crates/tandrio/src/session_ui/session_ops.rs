use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use agent::AgentDefinition;
use mcp::McpServerInfo;
use protocol::ConversationItem;
use shell::{
    sampler_config_from_route, AgentHost, DeleteError, HostError, RestoredQueueItem, RewindReport,
    SessionCommand, SessionEventReceiver, SessionHandle, SessionWiring,
};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot};
use tools::{AgentSnapshot, AgentStatus, PermissionDecision};

use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::tui::{skill_slash_entries, SystemKind};
use crate::ui::{OverlayCommand, OverlayKind, PromptQueueView, SessionView};

use super::restore::{apply_planned_restore, plan_restore, RestoreCapture};
use super::runtime::{AfterCancel, CancelWait, RouteMemory, SessionRuntime};
use super::UiOperation;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionOpenTarget {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) resume_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PostReplaceAction {
    None,
    Forked {
        source_id: String,
        title: Option<String>,
        into_worktree: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionReplaceRequest {
    pub(crate) operation: UiOperation,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) resume_path: Option<PathBuf>,
    pub(crate) abandon_path: Option<PathBuf>,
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
    pub(crate) items: chat::HistorySnapshot,
    pub(crate) worktree_root: Option<PathBuf>,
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
            worktree_root: None,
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
    let future = factory(SessionOpenTarget {
        cwd: request.cwd.clone(),
        resume_path: request.resume_path.clone(),
    });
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
pub(crate) async fn install_prepared_session(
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
    delete_rx: &mut Option<oneshot::Receiver<Result<(), DeleteError>>>,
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
    let shutdown_warnings = match handle.shutdown_tree_with_report().await {
        Ok(report) => format_tree_cleanup_warnings(&report),
        Err(err) => vec![format!("session shutdown failed: {err}")],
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
    *delete_rx = None;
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
        Err(_) => view.system("subagent list unavailable", SystemKind::Error),
    }
    for warning in shutdown_warnings {
        view.system(&warning, SystemKind::Error);
    }
    view.set_header(branch, &handle.cwd());
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
    bind_view_session_images(view, handle);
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
        wiring.policy.writable_roots =
            crate::config::resolve_writable_roots(target_cwd, raw_writable_roots)
                .map_err(|err| err.to_string())?;
    }
    Ok(())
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
    raw_writable_roots: Vec<PathBuf>,
) -> SessionFactory {
    Arc::new(move |target| {
        let default_cwd = cwd.clone();
        let target_cwd = target.cwd.unwrap_or_else(|| default_cwd.clone());
        let resume_path = target.resume_path;
        let definition = definition.clone();
        let memory = memory.clone();
        let permission = permission.clone();
        let wiring = wiring.clone();
        let live = live.clone();
        let raw_writable_roots = raw_writable_roots.clone();
        Box::pin(async move {
            let resume = resume_path.is_some();
            let config = memory.configuration_for_call(resume);
            let percent = live.load(Ordering::SeqCst);
            let sampler = sampler_config_from_route(&config.chosen, percent)?;
            let mut wiring = wiring;
            retarget_wiring_policy(&mut wiring, &default_cwd, &target_cwd, &raw_writable_roots)?;
            wiring.routes = config.routes.clone();
            wiring.default_thinking_level = config.default_thinking_level;
            wiring.startup_route = Some(memory.startup.clone());
            wiring.live_route = Some(memory.live.clone());
            wiring.active_route = Some(config.chosen);
            wiring = wiring.with_subagent_origins(config.origins);
            let handle = AgentHost::new_session_with_max_turns(
                target_cwd,
                definition,
                sampler,
                permission,
                resume_path,
                max_turns,
                wiring,
            )
            .await
            .map_err(|err| err.to_string())?;
            let prepared = PreparedSession::from_handle(handle).await?;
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
            prepared
                .guard
                .handle
                .as_ref()
                .ok_or_else(|| "replacement handle missing".to_string())?
                .replace_routes_with_provider_origins(
                    config.routes,
                    config.default_thinking_level,
                    memory.route_catalog_origins(config.catalog_provider_origins, bind_active),
                )
                .await?;
            Ok(prepared)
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

pub(crate) fn has_active_or_pending_background_tasks(handle: &SessionHandle) -> bool {
    !handle.running_tasks().is_empty()
        || handle.tasks().is_some_and(|tasks| {
            tasks
                .snapshots()
                .iter()
                .any(|snap| snap.status.is_running())
                || tasks.undelivered_count() > 0
        })
}

pub(crate) fn reject_fork_message(
    compact_running: bool,
    rewind_running: bool,
    tasks_busy: bool,
) -> &'static str {
    if rewind_running {
        "cannot fork while rewind is running"
    } else if compact_running {
        "cannot fork while compact is running"
    } else if tasks_busy {
        "cannot fork while background tasks are running or pending"
    } else {
        "cannot fork while a turn or queued prompt is pending"
    }
}

pub(crate) fn storage_layout_for_session_path(
    path: &Path,
) -> Result<chat::SessionStorageLayout, String> {
    let hash_dir = path
        .parent()
        .ok_or_else(|| "session storage layout unavailable".to_string())?;
    let sessions_dir = hash_dir
        .parent()
        .ok_or_else(|| "session storage layout unavailable".to_string())?;
    let dot_tandrio = sessions_dir
        .parent()
        .ok_or_else(|| "session storage layout unavailable".to_string())?;
    let root = dot_tandrio
        .parent()
        .ok_or_else(|| "session storage layout unavailable".to_string())?;
    if sessions_dir.file_name().and_then(|s| s.to_str()) != Some("sessions")
        || dot_tandrio.file_name().and_then(|s| s.to_str()) != Some(".tandrio")
    {
        return Err("session storage layout unavailable".to_string());
    }
    Ok(chat::SessionStorageLayout {
        root: root.to_path_buf(),
    })
}

pub(crate) fn format_retained_worktree_error(err: &str, path: &Path) -> String {
    let display = path.display().to_string();
    let quoted = format!("'{}'", display.replace('\'', "'\\''"));
    format!("{err} (worktree retained at {display}; remove with `git worktree remove {quoted}`)")
}

struct WorktreeRollbackGuard(Option<crate::worktree::CreatedWorktree>);

impl WorktreeRollbackGuard {
    fn take(&mut self) -> Option<crate::worktree::CreatedWorktree> {
        self.0.take()
    }

    async fn rollback_async(&mut self) {
        if let Some(created) = self.0.take() {
            let _ = tokio::task::spawn_blocking(move || {
                crate::worktree::remove_worktree(&created.source_root, &created.root)
            })
            .await;
        }
    }
}

impl Drop for WorktreeRollbackGuard {
    fn drop(&mut self) {
        if let Some(created) = self.0.take() {
            let _ = crate::worktree::remove_worktree(&created.source_root, &created.root);
        }
    }
}

async fn execute_fork_replace(
    src_cwd: PathBuf,
    session_path: PathBuf,
    fork_handle: shell::ForkHandle,
    worktree: bool,
    factory: SessionFactory,
) -> Result<PreparedSession, String> {
    let layout = storage_layout_for_session_path(&session_path)?;
    let mut created_guard = if worktree {
        let wt_base = layout.root.join(".tandrio").join("worktrees");
        let wt_cwd = src_cwd.clone();
        tokio::task::spawn_blocking(move || {
            crate::worktree::create_detached_worktree(&wt_base, &wt_cwd)
                .map(|wt| WorktreeRollbackGuard(Some(wt)))
        })
        .await
        .map_err(|err| format!("worktree task failed: {err}"))??
    } else {
        WorktreeRollbackGuard(None)
    };

    let target_cwd = created_guard
        .0
        .as_ref()
        .map(|wt| wt.cwd.clone())
        .unwrap_or(src_cwd);
    let canonical_cwd = match tokio::fs::canonicalize(&target_cwd).await {
        Ok(path) => path,
        Err(err) => {
            created_guard.rollback_async().await;
            return Err(format!("cannot resolve target cwd: {err}"));
        }
    };
    let workspace = match protocol::WorkspaceIdentity::new(
        "native".into(),
        canonical_cwd.clone(),
        Vec::new(),
    ) {
        Ok(workspace) => workspace,
        Err(err) => {
            created_guard.rollback_async().await;
            return Err(err.to_string());
        }
    };

    let target = chat::SessionTransactions::target(workspace);
    let transactions = chat::SessionTransactions::new(layout);
    let forked = match fork_handle.fork_history(transactions, target).await {
        Ok(forked) => forked,
        Err(err) => {
            created_guard.rollback_async().await;
            return Err(err);
        }
    };
    // History is now committed cleanly on disk; disarm rollback and report retained
    // worktree on any subsequent failure rather than destroying forked workspace state.
    let committed_wt = created_guard.take();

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

    match factory(SessionOpenTarget {
        cwd: Some(canonical_cwd),
        resume_path: Some(forked.path),
    })
    .await
    {
        Ok(mut prepared) => {
            prepared.worktree_root = committed_wt.map(|wt| wt.root);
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

pub(crate) fn start_fork_replace(
    handle: &SessionHandle,
    worktree: bool,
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
            view.system(&err, SystemKind::Error);
            return;
        }
    };
    let request = SessionReplaceRequest {
        operation: UiOperation::ForkingSession,
        cwd: None,
        resume_path: None,
        abandon_path: None,
        post_replace: PostReplaceAction::Forked {
            source_id: handle.session_id(),
            title,
            into_worktree: worktree,
        },
    };
    let future = Box::pin(execute_fork_replace(
        handle.cwd(),
        handle.session_path(),
        fork_handle,
        worktree,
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
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    let new_handle = create_new().await.map_err(|err| err.to_string())?;
    let mut guard = UninstalledHandleGuard::capture(new_handle);
    if let Err(err) = handle.shutdown_subagents().await {
        return Err(err.to_string());
    }
    let events = guard
        .handle
        .as_ref()
        .ok_or_else(|| "replacement handle missing".to_string())?
        .subscribe()
        .map_err(|err| format!("{err:?}"))?;
    let new_handle = guard
        .take()
        .ok_or_else(|| "replacement handle missing".to_string())?;
    match handle.shutdown_tree_with_report().await {
        Ok(report) => {
            for warning in format_tree_cleanup_warnings(&report) {
                eprintln!("{warning}");
            }
        }
        Err(err) => {
            eprintln!("session shutdown failed: {err}");
        }
    }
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
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    if session_is_empty(handle).await {
        match handle.delete_detailed().await {
            Ok(()) => {
                let _ = handle.shutdown_history().await;
                return Vec::new();
            }
            Err(err) => {
                let delete_warning = if err.message.starts_with("session delete failed:") {
                    err.message
                } else {
                    format!("session delete failed: {}", err.message)
                };
                let mut warnings = vec![delete_warning];
                let mut root_confirmed = err.actor_exited;
                if !err.actor_exited {
                    match handle.shutdown_tree_with_report().await {
                        Ok(report) => {
                            root_confirmed =
                                !report.unconfirmed_agent_paths.iter().any(|p| p == "/root");
                            warnings.extend(format_tree_cleanup_warnings(&report));
                        }
                        Err(shut_err) => {
                            warnings.push(format!("session shutdown failed: {shut_err}"));
                        }
                    }
                }
                if root_confirmed {
                    let _ = handle.shutdown_history().await;
                }
                return warnings;
            }
        }
    }
    shutdown_exit_with_warnings(handle, false).await
}

pub(crate) async fn shutdown_exit_with_warnings(
    handle: &SessionHandle,
    turn_running: bool,
) -> Vec<String> {
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    let (warnings, root_confirmed) = match handle.shutdown_tree_with_report().await {
        Ok(report) => {
            let root_confirmed = !report.unconfirmed_agent_paths.iter().any(|p| p == "/root");
            (format_tree_cleanup_warnings(&report), root_confirmed)
        }
        Err(err) => (vec![format!("session shutdown failed: {err}")], false),
    };
    if root_confirmed {
        let _ = handle.shutdown_history().await;
    }
    warnings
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
        warnings.push("session shutdown timed out".to_string());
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
    view.set_permission_ask(None);
    view.set_subagents(&[]);
    view.set_running_tasks(&[]);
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
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    *rewind_rx = Some(rx);
}

pub(crate) async fn confirm_delete(
    handle: &SessionHandle,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), DeleteError>>>,
    _view: &mut dyn SessionView,
) {
    *delete_rx = Some(handle.spawn_delete());
}

pub(crate) fn show_queued_permission(view: &mut dyn SessionView, ask: Option<&PermissionAsk>) {
    match ask {
        Some(ask) => {
            let name = ask.display_name();
            if let Some(preview) = ask.preview.as_ref() {
                view.set_permission_preview(&name, preview);
            } else {
                view.set_permission_ask(Some((&name, &ask.summary)));
            }
        }
        None => view.set_permission_ask(None),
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
        return;
    }
    show_queued_permission(view, Some(&ask));
    rt.active_ask = Some(ask);
}

pub(crate) fn promote_permission_ask(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    drop_closed_queued(rt);
    while let Some(next) = rt.queued_asks.pop_front() {
        if next.reply.is_closed() {
            continue;
        }
        show_queued_permission(view, Some(&next));
        rt.active_ask = Some(next);
        return;
    }
    view.set_permission_ask(None);
}

pub(crate) fn settle_idle_permissions(rt: &mut SessionRuntime, view: &mut dyn SessionView) {
    let dropped_active = take_closed_active(rt);
    drop_closed_queued(rt);
    if rt.active_ask.is_some() {
        return;
    }
    if !dropped_active && rt.queued_asks.is_empty() {
        return;
    }
    while let Some(next) = rt.queued_asks.pop_front() {
        if next.reply.is_closed() {
            continue;
        }
        show_queued_permission(view, Some(&next));
        rt.active_ask = Some(next);
        return;
    }
    if dropped_active {
        view.set_permission_ask(None);
    }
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
            let _ = ask.reply.send(PermissionDecision::Cancelled);
            dropped_active = true;
        }
    }
    let mut kept = VecDeque::new();
    while let Some(ask) = rt.queued_asks.pop_front() {
        if matches(&ask) {
            let _ = ask.reply.send(PermissionDecision::Cancelled);
        } else {
            kept.push_back(ask);
        }
    }
    rt.queued_asks = kept;
    if dropped_active {
        promote_permission_ask(rt, view);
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
    let _ = ask.reply.send(PermissionDecision::Cancelled);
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
    use super::format_tree_cleanup_warnings;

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
            warnings.iter().any(|w| w == "session shutdown timed out"),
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
        wiring.policy.writable_roots =
            crate::config::resolve_writable_roots(&old_cwd, &raw).unwrap();

        super::retarget_wiring_policy(&mut wiring, &old_cwd, &new_cwd, &raw).unwrap();
        assert_eq!(
            wiring.policy.writable_roots,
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
}
