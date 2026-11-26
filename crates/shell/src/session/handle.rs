use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat::rewind::CheckpointTaint;
use chat::ChatStateHandle;
use protocol::{ConversationItem, ImageSpan, ToolSpec};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot, watch};
use tools::{
    AgentControl, AgentSnapshot, FileOpLock, KillOutcome, PermissionHandle, SessionPolicy,
    SubagentError, TaskLogPage, TaskRecordSnapshot, ToolBridge, TreeCleanupReport,
};

use protocol::ThinkingLevel;

use super::{
    ExtensionOps, ExtensionSnapshot, FollowUpRoute, ForkSnapshot, InjectTestPause,
    ParentInputWatch, RewindRecheckHold, RewindState, RewindTestHold, RouteCatalogOrigins,
    RouteSnapshot, SessionCommand, SessionEventReceiver, SessionEventSender, SessionHub,
    ShutdownTestHold, SubagentAcceptSendHold, SubagentTaintTestHold, SubscribeError, TurnOutcome,
};
use crate::subagents::{AgentTreeManager, ChildSessionConfig};

pub const DEFAULT_HANDLE_RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_HANDLE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupMode {
    DescendantsOnly,
    FullTree,
    Delete,
}

#[derive(Default)]
struct CleanupTarget {
    chat: Option<ChatStateHandle>,
    changes: Option<Arc<super::ChangesLedger>>,
    hub: Option<SessionHub>,
    manager: Option<AgentTreeManager>,
}

#[derive(Default)]
struct CleanupProgress {
    confirmed_descendants: HashSet<String>,
    descendants_confirmed: bool,
    root_confirmed: bool,
    chat_delete_attempted: bool,
}

#[derive(Clone)]
struct InflightCleanup {
    mode: CleanupMode,
    tree_rx: watch::Receiver<Option<Result<TreeCleanupReport, String>>>,
    delete_rx: watch::Receiver<Option<Result<(), String>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteError {
    pub message: String,
    pub actor_exited: bool,
}

impl fmt::Display for DeleteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Actor-independent coordinator for bounded single-flight tree shutdown,
/// per-path confirmation caching, and retry-safe root deletion.
pub struct TreeCleanupCoordinator {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    session_path: PathBuf,
    cleanup_timeout_nanos: Arc<AtomicU64>,
    target: Mutex<CleanupTarget>,
    op_lock: Arc<tokio::sync::Mutex<CleanupProgress>>,
    inflight: Mutex<Option<InflightCleanup>>,
    delete_completed: AtomicBool,
    root_confirmed: AtomicBool,
    #[cfg(test)]
    panic_next_cleanup: AtomicBool,
}

impl TreeCleanupCoordinator {
    fn new(
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        session_path: PathBuf,
        cleanup_timeout_nanos: Arc<AtomicU64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cmd_tx,
            session_path,
            cleanup_timeout_nanos,
            target: Mutex::new(CleanupTarget::default()),
            op_lock: Arc::new(tokio::sync::Mutex::new(CleanupProgress::default())),
            inflight: Mutex::new(None),
            delete_completed: AtomicBool::new(false),
            root_confirmed: AtomicBool::new(false),
            #[cfg(test)]
            panic_next_cleanup: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub fn force_cleanup_panic_for_test(&self) {
        self.panic_next_cleanup.store(true, Ordering::Release);
    }

    pub(crate) fn bind_manager(&self, manager: AgentTreeManager) {
        self.target
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .manager = Some(manager);
    }

    pub(crate) fn manager(&self) -> Option<AgentTreeManager> {
        self.target
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .manager
            .clone()
    }

    fn set_chat(&self, chat: ChatStateHandle) {
        self.target.lock().unwrap_or_else(|p| p.into_inner()).chat = Some(chat);
    }

    fn set_changes(&self, changes: Option<Arc<super::ChangesLedger>>) {
        self.target
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .changes = changes;
    }

    fn set_hub(&self, hub: SessionHub) {
        self.target.lock().unwrap_or_else(|p| p.into_inner()).hub = Some(hub);
    }

    fn cleanup_timeout(&self) -> Duration {
        Duration::from_nanos(self.cleanup_timeout_nanos.load(Ordering::Acquire))
    }

    fn start_or_join_inflight(
        self: &Arc<Self>,
        mode: CleanupMode,
    ) -> InflightCleanup {
        let mut guard = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.as_ref() {
            // Serialize concurrent cleanup calls through single-flight; narrower
            // callers wait on the active watch before starting their wider step.
            return active.clone();
        }

        let (tree_tx, tree_rx) = watch::channel(None);
        let (delete_tx, delete_rx) = watch::channel(None);
        let inflight = InflightCleanup {
            mode,
            tree_rx,
            delete_rx,
        };
        *guard = Some(inflight.clone());
        drop(guard);

        let coord = Arc::clone(self);
        tokio::spawn(async move {
            coord.run_cleanup_worker(mode, tree_tx, delete_tx).await;
        });
        inflight
    }

    async fn run_cleanup_worker(
        self: Arc<Self>,
        mode: CleanupMode,
        tree_tx: watch::Sender<Option<Result<TreeCleanupReport, String>>>,
        delete_tx: watch::Sender<Option<Result<(), String>>>,
    ) {
        struct InflightResetGuard(Arc<TreeCleanupCoordinator>);
        impl Drop for InflightResetGuard {
            fn drop(&mut self) {
                *self.0.inflight.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
        }
        let reset_guard = InflightResetGuard(Arc::clone(&self));
        let (tree_res, delete_res) = self.execute_cleanup_worker(mode).await;
        drop(reset_guard);
        let _ = tree_tx.send(Some(tree_res));
        let _ = delete_tx.send(Some(delete_res));
    }

    async fn execute_cleanup_worker(
        &self,
        mode: CleanupMode,
    ) -> (Result<TreeCleanupReport, String>, Result<(), String>) {
        let mut progress = self.op_lock.lock().await;
        #[cfg(test)]
        if self.panic_next_cleanup.swap(false, Ordering::AcqRel) {
            panic!("injected cleanup worker panic");
        }
        if self.delete_completed.load(Ordering::Acquire) {
            return (Ok(TreeCleanupReport::default()), Ok(()));
        }

        let (manager, chat, changes) = {
            let t = self.target.lock().unwrap_or_else(|p| p.into_inner());
            (t.manager.clone(), t.chat.clone(), t.changes.clone())
        };

        let permanent = mode != CleanupMode::DescendantsOnly;
        let mut report = TreeCleanupReport::default();
        if let Some(ref manager) = manager {
            if !progress.descendants_confirmed {
                match manager
                    .shutdown_descendants_with_cache(&mut progress.confirmed_descendants, permanent)
                    .await
                {
                    Ok(desc) => {
                        if desc.is_clean() {
                            if permanent {
                                progress.descendants_confirmed = true;
                            } else {
                                // Keep-root path: admissions reopen after DescendantsOnly, so do
                                // not suppress stopping subsequently spawned/reloaded children.
                                progress.confirmed_descendants.clear();
                            }
                        } else {
                            merge_tree_cleanup_reports(&mut report, desc);
                        }
                    }
                    Err(err) => {
                        push_unique_str(&mut report.unconfirmed_agent_paths, "/root".to_string());
                        report.errors.push(("/root".to_string(), err.to_string()));
                    }
                }
            }
        } else if permanent {
            progress.descendants_confirmed = true;
        }

        if mode == CleanupMode::DescendantsOnly {
            return (Ok(report), Ok(()));
        }
        if mode == CleanupMode::Delete && !report.is_clean() {
            let delete_err = format_tree_cleanup_error("session delete failed", &report);
            return (Ok(report), Err(delete_err));
        }

        if !progress.root_confirmed {
            let (tx, rx) = oneshot::channel();
            if self
                .cmd_tx
                .send(SessionCommand::ConfirmShutdownWithReport { respond_to: tx })
                .is_err()
            {
                let err = "session actor closed before cleanup could be confirmed".to_string();
                return (Err(err.clone()), Err(err));
            }
            match rx.await {
                Err(_) => {
                    let err =
                        "session actor closed before cleanup could be confirmed".to_string();
                    return (Err(err.clone()), Err(err));
                }
                Ok(Err(msg)) => {
                    if manager.is_some() {
                        push_unique_str(&mut report.unconfirmed_agent_paths, "/root".to_string());
                        report.errors.push(("/root".to_string(), msg));
                    } else {
                        report.errors.push(("session".to_string(), msg));
                    }
                }
                Ok(Ok(root_report)) => {
                    if !root_report.cleanup_unconfirmed_task_ids.is_empty() || root_report.timed_out
                    {
                        for tid in &root_report.cleanup_unconfirmed_task_ids {
                            push_unique_str(
                                &mut report.cleanup_unconfirmed_task_ids,
                                tid.clone(),
                            );
                        }
                        if root_report.timed_out {
                            report.timed_out = true;
                        }
                        if manager.is_some() {
                            push_unique_str(
                                &mut report.unconfirmed_agent_paths,
                                "/root".to_string(),
                            );
                        }
                    } else {
                        progress.root_confirmed = true;
                        self.root_confirmed.store(true, Ordering::Release);
                    }
                }
            }
        }

        if mode == CleanupMode::FullTree {
            return (Ok(report), Ok(()));
        }

        // CleanupMode::Delete
        if !report.is_clean() {
            let delete_err = format_tree_cleanup_error("session delete failed", &report);
            return (Ok(report), Err(delete_err));
        }

        // All descendants and /root have cleanly confirmed; now quiesce ledger & unlink artifacts (children first, root last).
        if let Some(ledger) = changes.as_ref() {
            let path = chat
                .as_ref()
                .and_then(|c| c.persistent_path())
                .unwrap_or_else(|| self.session_path.clone());
            if ledger.stores_session(&path) {
                ledger.quiesce_for_delete().await;
            }
            ledger.wait_saves().await;
        }

        let delete_res = if let Some(chat) = chat.as_ref() {
            let persistent = chat.persistent_path();
            let first_attempt = !progress.chat_delete_attempted;
            progress.chat_delete_attempted = true;
            if first_attempt {
                match chat.delete().await {
                    Ok(()) => Ok(()),
                    Err(chat::ChatError::ActorClosed) => match persistent.as_deref() {
                        Some(path) => chat::remove_session_artifacts(path)
                            .await
                            .map_err(|err| err.to_string()),
                        None => Ok(()),
                    },
                    Err(other) => Err(other.to_string()),
                }
            } else {
                match persistent.as_deref() {
                    Some(path) => chat::remove_session_artifacts(path)
                        .await
                        .map_err(|err| err.to_string()),
                    None => Ok(()),
                }
            }
        } else {
            Ok(())
        };

        if delete_res.is_ok() {
            self.delete_completed.store(true, Ordering::Release);
        }
        (Ok(report), delete_res)
    }

    async fn await_watch_until<T: Clone>(
        mut rx: watch::Receiver<Option<Result<T, String>>>,
        deadline: tokio::time::Instant,
        total_timeout: Duration,
        closed_msg: &str,
        op: &str,
    ) -> Result<T, String> {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "session actor timed out waiting for {op} receipt after {total_timeout:?}"
            ));
        }
        tokio::time::timeout_at(deadline, async {
            loop {
                if let Some(result) = rx.borrow().clone() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return Err(closed_msg.to_string());
                }
            }
        })
        .await
        .map_err(|_| {
            format!("session actor timed out waiting for {op} receipt after {total_timeout:?}")
        })?
    }

    async fn await_tree_watch_until(
        rx: watch::Receiver<Option<Result<TreeCleanupReport, String>>>,
        deadline: tokio::time::Instant,
        total_timeout: Duration,
        op: &str,
    ) -> Result<TreeCleanupReport, String> {
        Self::await_watch_until(
            rx,
            deadline,
            total_timeout,
            "session actor closed before cleanup could be confirmed",
            op,
        )
        .await
    }

    async fn await_delete_watch_until(
        rx: watch::Receiver<Option<Result<(), String>>>,
        deadline: tokio::time::Instant,
        total_timeout: Duration,
    ) -> Result<(), String> {
        Self::await_watch_until(
            rx,
            deadline,
            total_timeout,
            "session actor closed before delete could be confirmed",
            "delete",
        )
        .await
    }

    pub async fn shutdown_subagents(self: &Arc<Self>) -> Result<(), SubagentError> {
        let has_manager = {
            let t = self.target.lock().unwrap_or_else(|p| p.into_inner());
            t.manager.is_some()
        };
        if !has_manager {
            return Ok(());
        }
        let timeout = self.cleanup_timeout();
        let deadline = tokio::time::Instant::now() + timeout;
        let inflight = self.start_or_join_inflight(CleanupMode::DescendantsOnly);
        let report = Self::await_tree_watch_until(
            inflight.tree_rx,
            deadline,
            timeout,
            "shutdown_subagents",
        )
        .await
        .map_err(SubagentError::Runtime)?;
        if report.is_clean() {
            Ok(())
        } else {
            Err(SubagentError::Runtime(format_tree_cleanup_error(
                "subagent tree shutdown incomplete",
                &report,
            )))
        }
    }

    pub async fn shutdown_tree_with_report(
        self: &Arc<Self>,
    ) -> Result<TreeCleanupReport, String> {
        let timeout = self.cleanup_timeout();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let inflight = self.start_or_join_inflight(CleanupMode::FullTree);
            let res = Self::await_tree_watch_until(
                inflight.tree_rx,
                deadline,
                timeout,
                "shutdown_tree_with_report",
            )
            .await;
            if inflight.mode == CleanupMode::DescendantsOnly {
                res?;
                continue;
            }
            return res;
        }
    }

    pub async fn shutdown_with_report(
        self: &Arc<Self>,
    ) -> Result<tools::ShutdownCleanupReport, String> {
        let report = self.shutdown_tree_with_report().await?;
        if !report.errors.is_empty() {
            if report.errors.len() == 1 && report.unconfirmed_agent_paths.len() <= 1 {
                return Err(report.errors[0].1.clone());
            }
            let detail = report
                .errors
                .iter()
                .map(|(path, err)| format!("{path}: {err}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(detail);
        }
        Ok(report.to_shutdown_report())
    }

    pub async fn shutdown(self: &Arc<Self>) -> Result<(), String> {
        self.shutdown_with_report().await.map(|_| ())
    }

    pub async fn delete(self: &Arc<Self>) -> Result<(), String> {
        self.delete_detailed().await.map_err(|err| err.message)
    }

    pub async fn delete_detailed(self: &Arc<Self>) -> Result<(), DeleteError> {
        if self.delete_completed.load(Ordering::Acquire) {
            return Ok(());
        }
        let timeout = self.cleanup_timeout();
        let use_direct_delete_cmd = {
            let t = self.target.lock().unwrap_or_else(|p| p.into_inner());
            let has_hook = t.hub.as_ref().is_some_and(|h| {
                h.before_delete
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_some()
            });
            t.manager.is_none() && (has_hook || t.chat.is_none())
        };
        if use_direct_delete_cmd {
            let (tx, rx) = oneshot::channel();
            self.cmd_tx
                .send(SessionCommand::Delete { respond_to: tx })
                .map_err(|_| DeleteError {
                    message: "session actor closed".to_string(),
                    actor_exited: true,
                })?;
            return match await_receipt(rx, timeout, "delete").await.and_then(|res| res) {
                Ok(()) => {
                    self.root_confirmed.store(true, Ordering::Release);
                    self.delete_completed.store(true, Ordering::Release);
                    Ok(())
                }
                Err(message) => Err(DeleteError {
                    message,
                    actor_exited: self.cmd_tx.is_closed(),
                }),
            };
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let inflight = self.start_or_join_inflight(CleanupMode::Delete);
            if inflight.mode != CleanupMode::Delete {
                let report = Self::await_tree_watch_until(
                    inflight.tree_rx,
                    deadline,
                    timeout,
                    "delete",
                )
                .await
                .map_err(|message| DeleteError {
                    message,
                    actor_exited: self.root_confirmed.load(Ordering::Acquire)
                        || self.cmd_tx.is_closed(),
                })?;
                if !report.is_clean() {
                    return Err(DeleteError {
                        message: format_tree_cleanup_error("session delete failed", &report),
                        actor_exited: self.root_confirmed.load(Ordering::Acquire)
                            || self.cmd_tx.is_closed(),
                    });
                }
                continue;
            }
            return Self::await_delete_watch_until(inflight.delete_rx, deadline, timeout)
                .await
                .map_err(|message| DeleteError {
                    message,
                    actor_exited: self.root_confirmed.load(Ordering::Acquire)
                        || self.cmd_tx.is_closed(),
                });
        }
    }
}

fn push_unique_str(vec: &mut Vec<String>, item: String) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

fn merge_tree_cleanup_reports(dst: &mut TreeCleanupReport, src: TreeCleanupReport) {
    for path in src.unconfirmed_agent_paths {
        push_unique_str(&mut dst.unconfirmed_agent_paths, path);
    }
    for task_id in src.cleanup_unconfirmed_task_ids {
        push_unique_str(&mut dst.cleanup_unconfirmed_task_ids, task_id);
    }
    dst.timed_out |= src.timed_out;
    dst.errors.extend(src.errors);
}

fn format_tree_cleanup_error(prefix: &str, report: &TreeCleanupReport) -> String {
    let mut parts = Vec::new();
    if !report.unconfirmed_agent_paths.is_empty() {
        parts.push(format!(
            "unconfirmed agents: [{}]",
            report.unconfirmed_agent_paths.join(", ")
        ));
    }
    if !report.cleanup_unconfirmed_task_ids.is_empty() {
        parts.push(format!(
            "unconfirmed background tasks: [{}]",
            report.cleanup_unconfirmed_task_ids.join(", ")
        ));
    }
    if report.timed_out {
        parts.push("timed out".to_string());
    }
    for (path, err) in &report.errors {
        parts.push(format!("{path}: {err}"));
    }
    format!("{prefix}: {}", parts.join("; "))
}

pub struct SubmittedOperation {
    pub operation_id: String,
    pub completion: oneshot::Receiver<Result<(), String>>,
}

pub struct SubmittedSkill {
    pub prompt_id: String,
    pub completion: oneshot::Receiver<Result<TurnOutcome, String>>,
}

/// Sees whether the session actor has dropped its mailbox.
#[derive(Clone)]
pub struct ActorExitProbe {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
}

impl ActorExitProbe {
    pub fn exited(&self) -> bool {
        self.cmd_tx.is_closed()
    }
}

pub struct SubmittedPrompt {
    pub prompt_id: String,
    pub accepted: oneshot::Receiver<Result<String, String>>,
    pub completion: oneshot::Receiver<TurnOutcome>,
}

impl fmt::Debug for SubmittedPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubmittedPrompt")
            .field("prompt_id", &self.prompt_id)
            .finish_non_exhaustive()
    }
}

pub struct SessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    event_rx: Mutex<Option<SessionEventReceiver>>,
    session_id: String,
    cwd: PathBuf,
    session_path: PathBuf,
    permission: Arc<dyn PermissionHandle>,
    policy: SessionPolicy,
    extensions: ExtensionOps,
    bridge: Option<Arc<ToolBridge>>,
    chat: Option<ChatStateHandle>,
    inject_pause: Arc<Mutex<Option<InjectTestPause>>>,
    rewind_test_hold: Arc<Mutex<Option<RewindTestHold>>>,
    live_route: Option<Arc<Mutex<RouteSnapshot>>>,
    shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
    shutdown_hold_epoch: Arc<AtomicU64>,
    events: Option<super::WeakSessionEventSender>,
    rewind: Option<Arc<RewindState>>,
    subagents_enabled: bool,
    subagent_taint_hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
    accept_send_hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
    hub: SessionHub,
    cleanup_coordinator: Arc<TreeCleanupCoordinator>,
    receipt_timeout_nanos: Arc<AtomicU64>,
    cleanup_timeout_nanos: Arc<AtomicU64>,
    changes: Option<Arc<super::ChangesLedger>>,
    /// Keeps a no-ledger subscription pending. A dropped sender would make
    /// `recv` ready forever and spin the session loop.
    changes_keepalive: Mutex<Vec<mpsc::UnboundedSender<tools::SessionChangesSnapshot>>>,
    tasks_coordinator: Arc<Mutex<super::SessionTaskCoordinator>>,
    live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    caller_taint: Option<Arc<crate::subagents::CallerTaintSession>>,
}

/// Cloneable control handle to a live session (without taking ownership of `event_rx`).
#[derive(Clone)]
pub(crate) struct SessionRef {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    session_id: String,
    session_path: PathBuf,
    bridge: Option<Arc<ToolBridge>>,
    chat: Option<ChatStateHandle>,
    events: Option<super::WeakSessionEventSender>,
    hub: SessionHub,
    receipt_timeout: Duration,
    live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    caller_taint: Option<Arc<crate::subagents::CallerTaintSession>>,
}

impl SessionRef {
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn session_path(&self) -> &PathBuf {
        &self.session_path
    }

    pub(crate) fn command_sender(&self) -> mpsc::UnboundedSender<SessionCommand> {
        self.cmd_tx.clone()
    }

    pub(crate) fn event_sender(&self) -> Option<super::WeakSessionEventSender> {
        self.events.clone()
    }

    #[cfg(test)]
    pub(crate) fn actor_exit_probe(&self) -> ActorExitProbe {
        ActorExitProbe {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn send(&self, cmd: SessionCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    #[cfg(test)]
    pub(crate) fn set_chat_for_test(&mut self, chat: Option<ChatStateHandle>) {
        self.chat = chat;
    }

    pub(crate) fn parent_input(&self) -> Arc<ParentInputWatch> {
        Arc::clone(&self.hub.parent_input)
    }

    pub(crate) fn live_root_policy(&self) -> Option<Arc<std::sync::RwLock<SessionPolicy>>> {
        self.live_root_policy.clone()
    }

    pub(crate) fn caller_taint(&self) -> Option<Arc<crate::subagents::CallerTaintSession>> {
        self.caller_taint.clone()
    }

    pub(crate) fn running_tasks(&self) -> Vec<tools::RunningTaskSnapshot> {
        running_tasks_from_bridge(self.bridge.as_ref())
    }

    pub(crate) async fn append_agent_message(
        &self,
        message: protocol::AgentMessageDraft,
    ) -> Result<protocol::AgentMessageReceipt, String> {
        append_agent_message_on_chat(self.chat.as_ref(), message).await
    }

    pub(crate) async fn snapshot_for_fork(&self) -> Result<ForkSnapshot, String> {
        fetch_snapshot_for_fork(&self.cmd_tx, self.receipt_timeout).await
    }

    pub(crate) async fn drain_agent_inbox(
        &self,
        wake_if_idle: bool,
        turn_id: Option<String>,
        origin_message_id: Option<String>,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<String, String> {
        send_drain_agent_inbox(
            &self.cmd_tx,
            self.receipt_timeout,
            wake_if_idle,
            turn_id,
            origin_message_id,
            execution_permit,
        )
        .await
    }
}

async fn await_receipt<T>(
    rx: oneshot::Receiver<T>,
    timeout: Duration,
    op: &str,
) -> Result<T, String> {
    tokio::time::timeout(timeout, rx)
        .await
        .map_err(|_| format!("session actor timed out waiting for {op} receipt after {timeout:?}"))?
        .map_err(|_| "session actor closed".to_string())
}

fn running_tasks_from_bridge(bridge: Option<&Arc<ToolBridge>>) -> Vec<tools::RunningTaskSnapshot> {
    match bridge {
        Some(bridge) => bridge.tasks.running_snapshots(),
        None => Vec::new(),
    }
}

async fn append_agent_message_on_chat(
    chat: Option<&ChatStateHandle>,
    message: protocol::AgentMessageDraft,
) -> Result<protocol::AgentMessageReceipt, String> {
    let chat = chat.ok_or_else(|| "session chat unavailable".to_string())?;
    chat.append_agent_message(message)
        .await
        .map_err(|err| err.to_string())
}

async fn fetch_items(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    timeout: Duration,
) -> Result<Vec<ConversationItem>, String> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(SessionCommand::GetItems { respond_to: tx })
        .map_err(|_| "session actor closed".to_string())?;
    await_receipt(rx, timeout, "items").await?
}

async fn fetch_snapshot_for_fork(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    timeout: Duration,
) -> Result<ForkSnapshot, String> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(SessionCommand::SnapshotForFork { respond_to: tx })
        .map_err(|_| "session actor closed".to_string())?;
    await_receipt(rx, timeout, "snapshot_for_fork").await?
}

async fn send_drain_agent_inbox(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    timeout: Duration,
    wake_if_idle: bool,
    turn_id: Option<String>,
    origin_message_id: Option<String>,
    execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<String, String> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(SessionCommand::DrainAgentInbox {
            wake_if_idle,
            turn_id,
            origin_message_id,
            execution_permit,
            accept: tx,
        })
        .map_err(|_| "session actor closed".to_string())?;
    await_receipt(rx, timeout, "drain_agent_inbox").await?
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_id", &self.session_id)
            .field("cwd", &self.cwd)
            .field("session_path", &self.session_path)
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    pub fn from_parts(
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        event_rx: SessionEventReceiver,
        session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
        permission: Arc<dyn PermissionHandle>,
    ) -> Self {
        let receipt_timeout_nanos = Arc::new(AtomicU64::new(
            DEFAULT_HANDLE_RECEIPT_TIMEOUT.as_nanos() as u64,
        ));
        let cleanup_timeout_nanos = Arc::new(AtomicU64::new(
            DEFAULT_HANDLE_CLEANUP_TIMEOUT.as_nanos() as u64,
        ));
        let cleanup_coordinator = TreeCleanupCoordinator::new(
            cmd_tx.clone(),
            session_path.clone(),
            Arc::clone(&cleanup_timeout_nanos),
        );
        Self {
            cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            session_id,
            cwd,
            session_path,
            permission,
            policy: SessionPolicy::default(),
            extensions: ExtensionOps::disabled(),
            bridge: None,
            chat: None,
            inject_pause: Arc::new(Mutex::new(None)),
            rewind_test_hold: Arc::new(Mutex::new(None)),
            live_route: None,
            shutdown_test_hold: Arc::new(Mutex::new(None)),
            shutdown_hold_epoch: Arc::new(AtomicU64::new(0)),
            events: None,
            rewind: None,
            subagents_enabled: true,
            subagent_taint_hold: Arc::new(Mutex::new(None)),
            accept_send_hold: Arc::new(Mutex::new(None)),
            hub: SessionHub::new(),
            cleanup_coordinator,
            receipt_timeout_nanos,
            cleanup_timeout_nanos,
            changes: None,
            changes_keepalive: Mutex::new(Vec::new()),
            tasks_coordinator: Arc::new(Mutex::new(super::SessionTaskCoordinator::new())),
            live_root_policy: None,
            caller_taint: None,
        }
    }

    pub fn cleanup_coordinator(&self) -> &Arc<TreeCleanupCoordinator> {
        &self.cleanup_coordinator
    }

    pub fn with_receipt_timeout(mut self, timeout: Duration) -> Self {
        self.set_receipt_timeout(timeout);
        self
    }

    pub fn set_receipt_timeout(&mut self, timeout: Duration) {
        self.set_receipt_timeout_for_test(timeout);
    }

    pub fn set_receipt_timeout_for_test(&self, timeout: Duration) {
        let nanos = timeout.as_nanos().min(u64::MAX as u128) as u64;
        self.receipt_timeout_nanos.store(nanos, Ordering::Release);
        self.cleanup_timeout_nanos.store(nanos, Ordering::Release);
    }

    fn receipt_timeout(&self) -> Duration {
        Duration::from_nanos(self.receipt_timeout_nanos.load(Ordering::Acquire))
    }

    async fn receipt<T>(
        &self,
        rx: oneshot::Receiver<T>,
        op: &str,
        cleanup: bool,
    ) -> Result<T, String> {
        let timeout = if cleanup {
            self.cleanup_coordinator.cleanup_timeout()
        } else {
            self.receipt_timeout()
        };
        await_receipt(rx, timeout, op).await
    }

    pub(crate) fn with_tasks_coordinator(
        mut self,
        coordinator: Arc<Mutex<super::SessionTaskCoordinator>>,
    ) -> Self {
        self.tasks_coordinator = coordinator;
        self
    }

    pub fn tasks_coordinator(&self) -> Arc<Mutex<super::SessionTaskCoordinator>> {
        Arc::clone(&self.tasks_coordinator)
    }

    pub(crate) fn with_changes(mut self, changes: Option<Arc<super::ChangesLedger>>) -> Self {
        self.cleanup_coordinator.set_changes(changes.clone());
        self.changes = changes;
        self
    }

    pub fn changes(&self) -> tools::SessionChangesSnapshot {
        match &self.changes {
            Some(ledger) => ledger.snapshot(),
            None => tools::SessionChangesSnapshot {
                parent_session_id: self.session_id.clone(),
                revision: 0,
                availability: tools::ChangesAvailability::Unavailable,
                durable: false,
                files: Vec::new(),
            },
        }
    }

    pub(crate) fn changes_ledger(&self) -> Option<Arc<super::ChangesLedger>> {
        self.changes.clone()
    }

    pub fn subscribe_changes(&self) -> mpsc::UnboundedReceiver<tools::SessionChangesSnapshot> {
        let mut keepalive = self
            .changes_keepalive
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(ledger) = &self.changes {
            keepalive.clear();
            return ledger.subscribe_display();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        keepalive.retain(|tx| !tx.is_closed());
        keepalive.push(tx);
        rx
    }

    pub(crate) fn with_inject_pause(
        mut self,
        inject_pause: Arc<Mutex<Option<InjectTestPause>>>,
    ) -> Self {
        self.inject_pause = inject_pause;
        self
    }

    pub fn set_inject_test_pause(&self, pause: Option<InjectTestPause>) {
        *self.inject_pause.lock().expect("inject pause") = pause;
    }

    pub(crate) fn with_rewind_test_hold(
        mut self,
        rewind_test_hold: Arc<Mutex<Option<RewindTestHold>>>,
    ) -> Self {
        self.rewind_test_hold = rewind_test_hold;
        self
    }

    pub fn set_rewind_test_hold(&self, hold: Option<RewindTestHold>) {
        *self.rewind_test_hold.lock().expect("rewind hold") = hold;
    }

    pub fn set_rewind_recheck_hold(&self, hold: Option<RewindRecheckHold>) {
        if let Some(rewind) = &self.rewind {
            rewind.set_recheck_hold(hold);
        }
    }

    pub(crate) fn rewind_state(&self) -> Option<Arc<RewindState>> {
        self.rewind.clone()
    }

    #[doc(hidden)]
    pub fn begin_idle_checkpoint_for_test(&self, prompt_index: u64) {
        if let Some(rewind) = &self.rewind {
            rewind.begin_prompt(prompt_index);
        }
    }

    pub(crate) fn with_live_route(mut self, live_route: Option<Arc<Mutex<RouteSnapshot>>>) -> Self {
        self.live_route = live_route;
        self
    }

    pub(crate) fn with_shutdown_test_hold(
        mut self,
        shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
    ) -> Self {
        self.shutdown_test_hold = shutdown_test_hold;
        self
    }

    pub(crate) fn with_shutdown_hold_epoch(mut self, epoch: Arc<AtomicU64>) -> Self {
        self.shutdown_hold_epoch = epoch;
        self
    }

    pub fn set_shutdown_test_hold(&self, hold: Option<ShutdownTestHold>) {
        *self.shutdown_test_hold.lock().expect("shutdown hold") = hold;
        self.shutdown_hold_epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn shutdown_test_hold_clearer(&self) -> Arc<dyn Fn() + Send + Sync> {
        let hold = Arc::clone(&self.shutdown_test_hold);
        let epoch = Arc::clone(&self.shutdown_hold_epoch);
        Arc::new(move || {
            *hold.lock().expect("shutdown hold") = None;
            epoch.fetch_add(1, Ordering::SeqCst);
        })
    }

    pub(crate) fn with_event_sender(mut self, events: SessionEventSender) -> Self {
        self.events = Some(events.downgrade());
        self
    }

    pub(crate) fn with_rewind(mut self, rewind: Arc<RewindState>) -> Self {
        self.rewind = Some(rewind);
        self
    }

    pub(crate) fn with_subagents_enabled(mut self, enabled: bool) -> Self {
        self.subagents_enabled = enabled;
        self
    }

    pub(crate) fn with_subagent_taint_hold(
        mut self,
        hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
    ) -> Self {
        self.subagent_taint_hold = hold;
        self
    }

    pub fn set_subagent_taint_test_hold(&self, hold: Option<SubagentTaintTestHold>) {
        *self
            .subagent_taint_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hold;
    }

    pub(crate) fn with_subagent_accept_send_hold(
        mut self,
        hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
    ) -> Self {
        self.accept_send_hold = hold;
        self
    }

    pub fn set_subagent_accept_send_hold(&self, hold: Option<SubagentAcceptSendHold>) {
        *self
            .accept_send_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hold;
    }

    pub(crate) fn with_hub(mut self, hub: SessionHub) -> Self {
        self.cleanup_coordinator.set_hub(hub.clone());
        self.hub = hub;
        self
    }

    pub(crate) fn hub(&self) -> SessionHub {
        self.hub.clone()
    }

    pub(crate) fn command_sender(&self) -> mpsc::UnboundedSender<SessionCommand> {
        self.cmd_tx.clone()
    }

    pub fn subagents_enabled(&self) -> bool {
        self.subagents_enabled
    }

    pub fn agent_control(&self) -> Option<Arc<dyn AgentControl>> {
        self.bridge
            .as_ref()
            .and_then(|bridge| bridge.agent_control())
    }

    pub async fn agent_snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager.snapshots().await;
        }
        match self.agent_control() {
            Some(control) => control.snapshots().await,
            None => Ok(Vec::new()),
        }
    }

    pub async fn terminate_agent(&self, target_path: &str) -> Result<TreeCleanupReport, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager.terminate_agent(target_path).await;
        }
        match self.agent_control() {
            Some(control) => control.terminate_agent(target_path).await,
            None => Err(SubagentError::Runtime(
                "agent tree manager unavailable".into(),
            )),
        }
    }

    pub async fn shutdown_subagents(&self) -> Result<(), SubagentError> {
        self.cleanup_coordinator.shutdown_subagents().await
    }

    pub async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager.list_tree_tasks().await;
        }
        match self.agent_control() {
            Some(control) => control.list_tree_tasks().await,
            None => self
                .list_tasks()
                .await
                .map_err(SubagentError::Runtime),
        }
    }

    pub async fn read_tree_task_log_page(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<TaskLogPage, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager
                .read_tree_task_log_page(owner_session_id, task_id, offset, length)
                .await;
        }
        match self.agent_control() {
            Some(control) => {
                control
                    .read_tree_task_log_page(owner_session_id, task_id, offset, length)
                    .await
            }
            None => {
                if owner_session_id.is_some_and(|sid| sid != self.session_id) {
                    return Err(SubagentError::NotFound);
                }
                self.read_task_log_page(task_id, offset, length)
                    .await
                    .map_err(SubagentError::Runtime)
            }
        }
    }

    pub async fn kill_tree_task(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
    ) -> Result<KillOutcome, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager.kill_tree_task(owner_session_id, task_id).await;
        }
        match self.agent_control() {
            Some(control) => control.kill_tree_task(owner_session_id, task_id).await,
            None => {
                if owner_session_id.is_some_and(|sid| sid != self.session_id) {
                    return Err(SubagentError::NotFound);
                }
                self.kill_task_from_ui(task_id)
                    .await
                    .map_err(SubagentError::Runtime)
            }
        }
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tool_definitions()
            .into_iter()
            .map(|spec| spec.name)
            .collect()
    }

    pub fn actor_exit_probe(&self) -> ActorExitProbe {
        ActorExitProbe {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    pub fn open_checkpoint_taints(&self) -> Option<Vec<CheckpointTaint>> {
        self.rewind.as_ref().and_then(|rewind| rewind.open_taints())
    }

    pub fn permission(&self) -> Arc<dyn PermissionHandle> {
        Arc::clone(&self.permission)
    }

    pub fn extensions(&self) -> ExtensionOps {
        self.extensions.clone()
    }

    pub fn live_route_slot(&self) -> Option<Arc<Mutex<RouteSnapshot>>> {
        self.live_route.clone()
    }

    pub fn file_op_lock(&self) -> Option<FileOpLock> {
        self.bridge
            .as_ref()
            .map(|bridge| bridge.file_op_lock().clone())
    }

    /// Lightweight running commands for this handle. No bridge yields an empty list.
    /// The registry itself is not returned.
    pub fn running_tasks(&self) -> Vec<tools::RunningTaskSnapshot> {
        running_tasks_from_bridge(self.bridge.as_ref())
    }

    pub fn tasks(&self) -> Option<Arc<tools::TaskRegistry>> {
        self.bridge.as_ref().map(|bridge| bridge.tasks.clone())
    }

    pub fn submit_prompt(&self, text: String) -> Result<SubmittedPrompt, String> {
        let prompt_id = uuid::Uuid::now_v7().to_string();
        let (accept_tx, accepted) = oneshot::channel();
        let (done_tx, completion) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SubmitSubagentPrompt {
                prompt_id: prompt_id.clone(),
                text,
                image_spans: Vec::new(),
                route: FollowUpRoute::Queue,
                accept: accept_tx,
                respond_to: done_tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        Ok(SubmittedPrompt {
            prompt_id,
            accepted,
            completion,
        })
    }

    pub async fn shutdown_tree_with_report(&self) -> Result<TreeCleanupReport, String> {
        self.cleanup_coordinator.shutdown_tree_with_report().await
    }

    pub async fn shutdown_with_report(&self) -> Result<tools::ShutdownCleanupReport, String> {
        self.cleanup_coordinator.shutdown_with_report().await
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.cleanup_coordinator.shutdown().await
    }

    pub async fn list_tasks(&self) -> Result<Vec<tools::TaskRecordSnapshot>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ListTasks { respond_to: tx })
            .map_err(|_| "session actor closed".to_string())?;
        self.receipt(rx, "list_tasks", false).await?
    }

    pub async fn read_task_log_page(
        &self,
        task_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<tools::TaskLogPage, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ReadTaskLogPage {
                task_id: task_id.to_string(),
                offset,
                length,
                respond_to: tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        self.receipt(rx, "read_task_log_page", false).await?
    }

    pub async fn kill_task_from_ui(&self, task_id: &str) -> Result<tools::KillOutcome, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::KillSessionTask {
                task_id: task_id.to_string(),
                respond_to: tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        self.receipt(rx, "kill_task_from_ui", true).await?
    }

    pub async fn background_active_bash(&self) -> Result<String, tools::TransferError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::BackgroundActiveBash { respond_to: tx })
            .map_err(|_| tools::TransferError::Other("session actor closed".to_string()))?;
        self.receipt(rx, "background_active_bash", false)
            .await
            .map_err(tools::TransferError::Other)?
    }

    pub async fn snapshot_for_subagent(&self) -> Result<ChildSessionConfig, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SnapshotForSubagent { respond_to: tx })
            .map_err(|_| "session actor closed".to_string())?;
        self.receipt(rx, "snapshot_for_subagent", false).await?
    }

    pub async fn snapshot_for_fork(&self) -> Result<ForkSnapshot, String> {
        fetch_snapshot_for_fork(&self.cmd_tx, self.receipt_timeout()).await
    }

    pub async fn drain_agent_inbox(
        &self,
        wake_if_idle: bool,
        turn_id: Option<String>,
        origin_message_id: Option<String>,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<String, String> {
        send_drain_agent_inbox(
            &self.cmd_tx,
            self.receipt_timeout(),
            wake_if_idle,
            turn_id,
            origin_message_id,
            execution_permit,
        )
        .await
    }

    pub(crate) fn session_ref(&self) -> SessionRef {
        SessionRef {
            cmd_tx: self.cmd_tx.clone(),
            session_id: self.session_id.clone(),
            session_path: self.session_path.clone(),
            bridge: self.bridge.clone(),
            chat: self.chat.clone(),
            events: self.events.clone(),
            hub: self.hub.clone(),
            receipt_timeout: self.receipt_timeout(),
            live_root_policy: self.live_root_policy.clone(),
            caller_taint: self.caller_taint.clone(),
        }
    }

    pub(crate) fn caller_taint(&self) -> Option<Arc<crate::subagents::CallerTaintSession>> {
        self.caller_taint.clone()
    }

    pub(crate) fn with_caller_taint(
        mut self,
        caller_taint: Option<Arc<crate::subagents::CallerTaintSession>>,
    ) -> Self {
        self.caller_taint = caller_taint;
        self
    }

    pub fn update_live_policy(&self, policy: SessionPolicy) {
        if let Some(live) = &self.live_root_policy {
            *live.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = policy;
        }
    }

    pub fn live_root_policy(&self) -> Option<Arc<std::sync::RwLock<SessionPolicy>>> {
        self.live_root_policy.clone()
    }

    pub(crate) fn with_live_root_policy(
        mut self,
        live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    ) -> Self {
        self.live_root_policy = live_root_policy;
        self
    }

    pub(crate) fn with_session_policy(mut self, policy: SessionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_extensions(mut self, extensions: ExtensionOps) -> Self {
        self.extensions = extensions;
        self
    }

    pub(crate) fn with_bridge(mut self, bridge: Arc<ToolBridge>) -> Self {
        self.bridge = Some(bridge);
        self
    }

    pub(crate) fn with_chat(mut self, chat: ChatStateHandle) -> Self {
        self.cleanup_coordinator.set_chat(chat.clone());
        self.chat = Some(chat);
        self
    }

    pub fn policy(&self) -> &SessionPolicy {
        &self.policy
    }

    pub fn send(&self, cmd: SessionCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn queue_remove(&self, prompt_id: String) {
        self.send(SessionCommand::QueueRemove { prompt_id });
    }

    pub fn queue_reorder(&self, prompt_id: String, delta: i32) {
        self.send(SessionCommand::QueueReorder { prompt_id, delta });
    }

    pub fn queue_take(&self, prompt_id: String) -> oneshot::Receiver<Option<String>> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::QueueTake {
            prompt_id,
            respond_to: tx,
        });
        rx
    }

    pub fn queue_begin_edit(&self, prompt_id: String) {
        self.send(SessionCommand::QueueBeginEdit { prompt_id });
    }

    pub fn queue_abort_edit(&self, drain: bool) {
        self.send(SessionCommand::QueueAbortEdit { drain });
    }

    pub fn queue_edit(
        &self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        drain: bool,
    ) {
        self.send(SessionCommand::QueueEdit {
            prompt_id,
            text,
            image_spans,
            drain,
        });
    }

    pub fn queue_send_now(&self, prompt_id: String) {
        self.send(SessionCommand::QueueSendNow { prompt_id });
    }

    pub fn subscribe(&self) -> Result<SessionEventReceiver, SubscribeError> {
        self.event_rx
            .lock()
            .expect("session subscribe")
            .take()
            .ok_or(SubscribeError::AlreadySubscribed)
    }

    pub fn session_id(&self) -> String {
        self.session_id.clone()
    }

    pub fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }

    pub fn session_path(&self) -> PathBuf {
        self.session_path.clone()
    }

    pub fn image_store(&self) -> Option<Arc<chat::SessionImageStore>> {
        match self.chat.as_ref() {
            Some(chat) => chat.image_store(),
            None => None,
        }
    }

    pub async fn items(&self) -> Result<Vec<ConversationItem>, String> {
        fetch_items(&self.cmd_tx, self.receipt_timeout()).await
    }

    pub async fn append_agent_message(
        &self,
        message: protocol::AgentMessageDraft,
    ) -> Result<protocol::AgentMessageReceipt, String> {
        append_agent_message_on_chat(self.chat.as_ref(), message).await
    }

    pub async fn rewind_history(&self) -> Result<Vec<ConversationItem>, String> {
        if let Some(chat) = &self.chat {
            return chat.rewind_history().await.map_err(|err| err.to_string());
        }
        self.items().await
    }

    pub async fn push_item(&self, item: ConversationItem) -> Result<(), String> {
        let chat = self
            .chat
            .as_ref()
            .ok_or_else(|| "session chat unavailable".to_string())?;
        chat.push_item(item).await.map_err(|err| err.to_string())
    }

    pub async fn delete(&self) -> Result<(), String> {
        self.cleanup_coordinator.delete().await
    }

    pub async fn delete_detailed(&self) -> Result<(), DeleteError> {
        self.cleanup_coordinator.delete_detailed().await
    }

    pub fn spawn_delete(&self) -> oneshot::Receiver<Result<(), DeleteError>> {
        let (tx, rx) = oneshot::channel();
        let coord = Arc::clone(&self.cleanup_coordinator);
        tokio::spawn(async move {
            let _ = tx.send(coord.delete_detailed().await);
        });
        rx
    }

    pub async fn set_model(
        &self,
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetModel {
            model,
            context_window,
            max_completion_tokens,
            respond_to: tx,
        });
        self.receipt(rx, "set_model", false).await?
    }

    pub async fn replace_routes(
        &self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReplaceRoutes {
            routes,
            default_thinking_level,
            origins: None,
            respond_to: tx,
        });
        self.receipt(rx, "replace_routes", false).await
    }

    pub async fn replace_routes_with_provider_origins(
        &self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
        origins: RouteCatalogOrigins,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReplaceRoutes {
            routes,
            default_thinking_level,
            origins: Some(origins),
            respond_to: tx,
        });
        self.receipt(rx, "replace_routes_with_provider_origins", false)
            .await
    }

    pub async fn set_route(&self, route_name: String, model_id: String) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetRoute {
            route_name,
            model_id,
            respond_to: tx,
        });
        self.receipt(rx, "set_route", false).await?
    }

    pub async fn set_effort(&self, level: ThinkingLevel) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetEffort {
            level,
            respond_to: tx,
        });
        self.receipt(rx, "set_effort", false).await?
    }

    pub fn set_auto_compact_threshold(&self, percent: u8) {
        self.send(SessionCommand::SetAutoCompactThreshold { percent });
    }

    pub async fn auto_compact_threshold_percent(&self) -> Result<u8, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReadAutoCompactThreshold { respond_to: tx });
        self.receipt(rx, "auto_compact_threshold_percent", false)
            .await
    }

    pub fn extension_snapshot(&self) -> ExtensionSnapshot {
        self.extensions.snapshot()
    }

    pub fn mcp_snapshot(&self) -> Option<mcp::McpRuntimeSnapshot> {
        self.extensions.mcp_snapshot()
    }

    pub fn mcp_status(&self) -> Vec<mcp::McpServerInfo> {
        self.extensions.mcp_status()
    }

    pub fn skills_status(&self) -> Vec<SkillInfo> {
        self.extensions.skills_status()
    }

    pub fn skills_diagnostics(&self) -> Vec<skills::SkillDiagnostic> {
        self.extensions.skills_diagnostics()
    }

    pub fn tool_definitions(&self) -> Vec<ToolSpec> {
        self.bridge
            .as_ref()
            .map(|bridge| bridge.tool_definitions())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn test_bridge(&self) -> Option<Arc<ToolBridge>> {
        self.bridge.clone()
    }

    pub fn submit_skill(
        &self,
        name: String,
        args: String,
        original_input: String,
    ) -> SubmittedSkill {
        self.submit_skill_with_images(name, args, original_input, Vec::new())
    }

    pub fn submit_skill_with_images(
        &self,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<protocol::ImageSpan>,
    ) -> SubmittedSkill {
        let prompt_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCommand::SkillPrompt {
            prompt_id: prompt_id.clone(),
            name,
            args,
            original_input,
            image_spans,
            respond_to: tx,
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedSkill {
                prompt_id,
                completion: failed_rx,
            };
        }
        let (out_tx, out_rx) = oneshot::channel();
        tokio::spawn(async move {
            match rx.await {
                Ok(outcome) => {
                    let _ = out_tx.send(Ok(outcome));
                }
                Err(_) => {
                    let _ = out_tx.send(Err("session actor closed".into()));
                }
            }
        });
        SubmittedSkill {
            prompt_id,
            completion: out_rx,
        }
    }

    pub fn submit_skills_reload(&self) -> SubmittedOperation {
        let operation_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCommand::SkillsReload {
            operation_id: operation_id.clone(),
            respond_to: tx,
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedOperation {
                operation_id,
                completion: failed_rx,
            };
        }
        SubmittedOperation {
            operation_id,
            completion: rx,
        }
    }

    pub fn submit_set_skill_enabled(&self, name: String, enabled: bool) -> SubmittedOperation {
        let operation_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCommand::SetSkillEnabled {
            name,
            enabled,
            respond_to: tx,
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedOperation {
                operation_id,
                completion: failed_rx,
            };
        }
        SubmittedOperation {
            operation_id,
            completion: rx,
        }
    }

    pub fn submit_reconnect(&self) -> SubmittedOperation {
        self.submit_mcp_reconnect_inner(None)
    }

    pub fn submit_mcp_reconnect(&self, server: String) -> SubmittedOperation {
        self.submit_mcp_reconnect_inner(Some(server))
    }

    pub fn submit_reload(&self) -> SubmittedOperation {
        self.submit_extension_op(false, None)
    }

    fn submit_mcp_reconnect_inner(&self, server: Option<String>) -> SubmittedOperation {
        self.submit_extension_op(true, server)
    }

    fn submit_extension_op(&self, reconnect: bool, server: Option<String>) -> SubmittedOperation {
        let operation_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = if reconnect {
            SessionCommand::Reconnect {
                operation_id: operation_id.clone(),
                server,
                respond_to: tx,
            }
        } else {
            SessionCommand::Reload {
                operation_id: operation_id.clone(),
                respond_to: tx,
            }
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedOperation {
                operation_id,
                completion: failed_rx,
            };
        }
        SubmittedOperation {
            operation_id,
            completion: rx,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_delete_sets_completed_and_reports_live_actor_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("direct-delete.jsonl");
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let coord = TreeCleanupCoordinator::new(
            cmd_tx,
            path,
            Arc::new(AtomicU64::new(Duration::from_secs(5).as_nanos() as u64)),
        );

        // 1. Live actor returns Err -> actor_exited must be false while cmd_rx is open.
        let recv_task = tokio::spawn(async move {
            match cmd_rx.recv().await {
                Some(SessionCommand::Delete { respond_to }) => {
                    let _ = respond_to.send(Err("busy deleting".into()));
                }
                _ => panic!("unexpected cmd"),
            }
            cmd_rx
        });
        let err = coord.delete_detailed().await.unwrap_err();
        assert_eq!(err.message, "busy deleting");
        assert!(
            !err.actor_exited,
            "failed direct delete with live cmd_tx must report actor_exited=false"
        );
        let mut cmd_rx = recv_task.await.unwrap();

        // 2. Successful direct delete sets root_confirmed & delete_completed so subsequent
        //    delete_detailed() short-circuits even after mailbox drops.
        let recv_ok = tokio::spawn(async move {
            match cmd_rx.recv().await {
                Some(SessionCommand::Delete { respond_to }) => {
                    let _ = respond_to.send(Ok(()));
                }
                _ => panic!("unexpected cmd"),
            }
            drop(cmd_rx);
        });
        coord.delete_detailed().await.unwrap();
        recv_ok.await.unwrap();
        assert!(coord.root_confirmed.load(Ordering::Acquire));
        assert!(coord.delete_completed.load(Ordering::Acquire));
        coord
            .delete_detailed()
            .await
            .expect("second delete_detailed should short-circuit via delete_completed");
    }
}
