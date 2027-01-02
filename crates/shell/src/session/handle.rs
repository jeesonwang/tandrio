use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use chat::rewind::CheckpointTaint;
use chat::ChatStateHandle;
use protocol::{ImageSpan, ToolSpec};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot, watch};
use tools::{
    AgentControl, AgentSnapshot, FileOpLock, KillOutcome, PermissionHandle, SessionPolicy,
    SubagentError, TaskLogPage, TaskRecordSnapshot, ToolBridge, TreeCleanupReport,
};

use protocol::ThinkingLevel;

use super::client_prompt::ClientSubmission;
#[cfg(any(test, feature = "test-support"))]
use super::{
    ContextSnapshotReadHold, InjectTestPause, RewindRecheckHold, RewindTestHold, ShutdownTestHold,
    SubagentAcceptSendHold, SubagentTaintTestHold,
};
use super::{
    ExtensionOps, ExtensionSnapshot, FollowUpRoute, ForkSnapshot, ParentInputWatch, RewindState,
    RouteCatalogOrigins, RouteSnapshot, SessionCommand, SessionEventReceiver, SessionEventSender,
    SessionHub, SubscribeError, TurnOutcome,
};
use crate::subagents::{AgentTreeManager, ChildSessionConfig};

pub type ClientPromptReceipts = (
    oneshot::Receiver<Result<chat::PromptAccepted, chat::PromptInsertError>>,
    oneshot::Receiver<TurnOutcome>,
);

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

type TreeCleanupResult = Result<TreeCleanupReport, String>;

#[derive(Clone)]
struct InflightCleanup {
    mode: CleanupMode,
    tree_rx: watch::Receiver<Option<TreeCleanupResult>>,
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
    residency: Mutex<ResidentHold>,
    retirement: OnceLock<watch::Receiver<Option<TreeCleanupResult>>>,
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
            residency: Mutex::new(ResidentHold(None)),
            retirement: OnceLock::new(),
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

    fn start_or_join_inflight(self: &Arc<Self>, mode: CleanupMode) -> InflightCleanup {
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

        let (manager, chat, changes, hub) = {
            let t = self.target.lock().unwrap_or_else(|p| p.into_inner());
            (
                t.manager.clone(),
                t.chat.clone(),
                t.changes.clone(),
                t.hub.clone(),
            )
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
                if hub
                    .as_ref()
                    .is_some_and(|h| h.root_shutdown_clean.load(Ordering::Acquire))
                {
                    progress.root_confirmed = true;
                    self.root_confirmed.store(true, Ordering::Release);
                } else {
                    let err = "session actor closed before cleanup could be confirmed".to_string();
                    return (Err(err.clone()), Err(err));
                }
            } else {
                match rx.await {
                    Err(_) => {
                        if hub
                            .as_ref()
                            .is_some_and(|h| h.root_shutdown_clean.load(Ordering::Acquire))
                        {
                            progress.root_confirmed = true;
                            self.root_confirmed.store(true, Ordering::Release);
                        } else {
                            let err = "session actor closed before cleanup could be confirmed"
                                .to_string();
                            return (Err(err.clone()), Err(err));
                        }
                    }
                    Ok(Err(msg)) => {
                        if manager.is_some() {
                            push_unique_str(
                                &mut report.unconfirmed_agent_paths,
                                "/root".to_string(),
                            );
                            report.errors.push(("/root".to_string(), msg));
                        } else {
                            report.errors.push(("session".to_string(), msg));
                        }
                    }
                    Ok(Ok(root_report)) => {
                        if !root_report.cleanup_unconfirmed_task_ids.is_empty()
                            || root_report.timed_out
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

    pub(crate) fn is_root_confirmed(&self) -> bool {
        self.root_confirmed.load(Ordering::Acquire)
    }

    async fn shutdown_history(&self) -> Result<(), String> {
        let chat = self
            .target
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat
            .clone();
        if let Some(chat) = chat {
            chat.shutdown_history()
                .await
                .map_err(|err| err.to_string())?;
        }
        if self.is_root_confirmed() {
            self.residency.lock().expect("residency").0.take();
        }
        Ok(())
    }

    async fn retire(self: &Arc<Self>) -> Result<TreeCleanupReport, String> {
        let update = self.retirement.get_or_init(|| {
            let (report, update) = watch::channel(None);
            let cleanup = self.clone();
            // The waiter can time out or be dropped without taking ownership
            // of cleanup away from this retiring session.
            tokio::spawn(async move { cleanup.finish_retirement(report).await });
            update
        });
        let wait = self.cleanup_timeout();
        Self::await_tree_watch_until(
            update.clone(),
            tokio::time::Instant::now() + wait,
            wait,
            "session retirement",
        )
        .await
    }

    async fn finish_retirement(self: Arc<Self>, update: watch::Sender<Option<TreeCleanupResult>>) {
        let mut retry_delay = Duration::from_millis(150);
        loop {
            let mut report = self.shutdown_tree_with_report().await;
            let done = if self.is_root_confirmed() {
                match self.shutdown_history().await {
                    Ok(()) => report.as_ref().is_ok_and(TreeCleanupReport::is_clean),
                    Err(error) => {
                        match &mut report {
                            Ok(report) => report.errors.push(("history".into(), error)),
                            Err(report) => {
                                report.push_str(&format!("; history cleanup failed: {error}"))
                            }
                        }
                        false
                    }
                }
            } else {
                false
            };
            update.send_replace(Some(report));
            if done {
                return;
            }
            tokio::time::sleep(retry_delay).await;
            retry_delay = (retry_delay * 2).min(Duration::from_secs(5));
        }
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
        let report =
            Self::await_tree_watch_until(inflight.tree_rx, deadline, timeout, "shutdown_subagents")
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

    pub async fn shutdown_tree_with_report(self: &Arc<Self>) -> Result<TreeCleanupReport, String> {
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
            return match await_receipt(rx, timeout, "delete")
                .await
                .and_then(|res| res)
            {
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
                let report =
                    Self::await_tree_watch_until(inflight.tree_rx, deadline, timeout, "delete")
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

pub struct SubmittedResourcesReload {
    pub operation_id: String,
    pub completion: oneshot::Receiver<Result<String, String>>,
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

// An unconfirmed owner must keep its residency charged even when its last
// Rust handle is dropped. Only confirmed actor + writer shutdown releases it.
struct ResidentHold(Option<protocol::ContentReservation>);
impl Drop for ResidentHold {
    fn drop(&mut self) {
        if let Some(lease) = self.0.take() {
            lease.forfeit();
        }
    }
}

pub struct SessionHandle {
    pub(super) request_surfaces: Weak<Mutex<super::ForkSurfaceSlot>>,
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
    #[cfg(any(test, feature = "test-support"))]
    turn_hooks: super::TurnTestHooks,
    live_route: Option<Arc<Mutex<RouteSnapshot>>>,
    effort_auto: Arc<AtomicBool>,
    #[cfg(any(test, feature = "test-support"))]
    actor_hooks: super::ActorTestHooks,
    events: Option<super::WeakSessionEventSender>,
    rewind: Option<Arc<RewindState>>,
    subagents_enabled: bool,
    hub: SessionHub,
    cleanup_coordinator: Arc<TreeCleanupCoordinator>,
    receipt_timeout_nanos: Arc<AtomicU64>,
    #[cfg(any(test, feature = "test-support"))]
    cleanup_timeout_nanos: Arc<AtomicU64>,
    changes: Option<Arc<super::ChangesLedger>>,
    turn_gate: Arc<()>,
    budget: Option<Arc<protocol::ContentBudget>>,
    discovery_files: Option<Arc<dyn tools::FileBackend>>,
    workspace: Option<protocol::WorkspaceIdentity>,
    authorized_workspace: Option<protocol::WorkspaceIdentity>,
    workspace_trust_source: Option<Arc<dyn crate::host::WorkspaceTrustSource>>,
    /// Keeps a no-ledger subscription pending. A dropped sender would make
    /// `recv` ready forever and spin the session loop.
    changes_keepalive: Mutex<Vec<mpsc::UnboundedSender<tools::SessionChangesSnapshot>>>,
    tasks_coordinator: Arc<Mutex<super::SessionTaskCoordinator>>,
    live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    caller_taint: Option<Arc<crate::subagents::CallerTaintSession>>,
    tandrio_home: Option<PathBuf>,
    protected_skill_roots: Vec<PathBuf>,
    repo_root: Option<PathBuf>,
    auto_title_enabled: bool,
    role_catalog: Arc<std::sync::RwLock<agent::RoleCatalog>>,
}

/// Cloneable control handle to a live session (without taking ownership of `event_rx`).
#[derive(Clone)]
pub(crate) struct SessionRef {
    cwd: PathBuf,
    workspace: Option<protocol::WorkspaceIdentity>,
    pub(crate) request_surfaces: Weak<Mutex<super::ForkSurfaceSlot>>,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    session_id: String,
    session_path: PathBuf,
    extensions: ExtensionOps,
    // The bridge owns the agent control, whose tree stores this reference.
    // Only the live session and its actor should keep the bridge alive.
    bridge: Weak<ToolBridge>,
    chat: Option<ChatStateHandle>,
    events: Option<super::WeakSessionEventSender>,
    hub: SessionHub,
    receipt_timeout: Duration,
    live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    caller_taint: Option<Arc<crate::subagents::CallerTaintSession>>,
}

impl SessionRef {
    pub(crate) fn running_turn(&self) -> Option<super::TurnKey> {
        self.hub.admission.running_key()
    }

    /// An inherited workspace is kept alive by the root. Never infer a shared
    /// workspace from a child-supplied task cwd, a log path or a tool argument.
    pub(crate) fn shares_workspace(&self, root: &Self) -> bool {
        self.cwd.is_absolute() && self.has_cwd(&root.cwd) && self.workspace == root.workspace
    }

    pub(crate) fn has_cwd(&self, cwd: &std::path::Path) -> bool {
        self.cwd == cwd
    }

    pub(crate) fn can_receive_tasks(&self) -> bool {
        !self.cmd_tx.is_closed()
            && self.events.is_some()
            && self.chat.is_some()
            && !self.hub.root_shutdown_clean.load(Ordering::Acquire)
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn session_path(&self) -> &PathBuf {
        &self.session_path
    }

    pub(crate) fn extensions(&self) -> &ExtensionOps {
        &self.extensions
    }

    pub(crate) fn bridge(&self) -> Option<Arc<ToolBridge>> {
        self.bridge.upgrade()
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
    pub(crate) async fn scan_agents_and_roles_candidate_for_test(
        &self,
        reload_roles: bool,
    ) -> Result<Option<super::reload::AgentsAndRolesCandidate>, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ScanAgentsAndRolesCandidateForTest {
                reload_roles,
                respond_to: tx,
            })
            .is_err()
        {
            return Err("session actor closed".to_string());
        }
        rx.await
            .unwrap_or_else(|_| Err("session actor dropped response".to_string()))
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
        running_tasks_from_bridge(self.bridge().as_deref())
    }

    pub(crate) fn result_chat(&self) -> chat::ChatResult<&ChatStateHandle> {
        self.chat.as_ref().ok_or(chat::ChatError::ActorClosed)
    }

    pub(crate) async fn append_agent_message(
        &self,
        message: protocol::AgentMessageDraft,
    ) -> chat::ChatResult<protocol::AgentMessageReceipt> {
        let chat = self.chat.as_ref().ok_or(chat::ChatError::ActorClosed)?;
        let report = message
            .background_tasks
            .as_ref()
            .filter(|_| message.kind == protocol::AgentMessageKind::TurnResult)
            .and_then(|report| report.clone().for_owner(&message.sender_path));
        // Followups are prompts in the recipient, not replies to fold.
        let notification = self
            .events
            .as_ref()
            .filter(|_| {
                message.kind != protocol::AgentMessageKind::Followup
                    && (!message.body.trim().is_empty() || report.is_some())
            })
            .map(|events| {
                (
                    events,
                    super::SessionEvent::AgentMessageReceived {
                        message_id: message.message_id.clone(),
                        sender_path: message.sender_path.clone(),
                        body: message.body.clone(),
                        background_tasks: report,
                        truncated: message.truncated,
                        is_result: message.kind == protocol::AgentMessageKind::TurnResult,
                    },
                )
            });
        let receipt = chat.append_agent_message(message).await?;
        if let Some((events, event)) = notification {
            // A dropped display event must not retry an already committed delivery.
            let _ = events.send(event);
        }
        Ok(receipt)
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

fn running_tasks_from_bridge(bridge: Option<&ToolBridge>) -> Vec<tools::RunningTaskSnapshot> {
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
) -> Result<chat::HistorySnapshot, String> {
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

#[derive(Clone)]
pub struct SubagentHostHandle {
    cleanup_coordinator: Arc<TreeCleanupCoordinator>,
    control: Option<Arc<dyn AgentControl>>,
}

impl SubagentHostHandle {
    /// Cancel the selected child turn, returning an immutable snapshot of
    /// cleanup results and tasks already moved to a different owner.
    pub async fn cancel_subagent_turn_with_report(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: &str,
    ) -> Result<(tools::HostCancelOutcome, Vec<TaskRecordSnapshot>), SubagentError> {
        self.cleanup_coordinator
            .manager()
            .ok_or_else(|| SubagentError::Runtime("agent tree manager unavailable".into()))?
            .cancel_agent_turn_with_report(
                root_session_id,
                target_session_id,
                Some(expected_turn_id),
            )
            .await
    }

    /// Clear only pending agent mail when the view had no active turn.
    pub async fn cancel_idle_followups(
        &self,
        root_session_id: &str,
        target_session_id: &str,
    ) -> Result<tools::HostCancelOutcome, SubagentError> {
        match self.cleanup_coordinator.manager() {
            Some(manager) => {
                manager
                    .cancel_idle_followups(root_session_id, target_session_id)
                    .await
            }
            None => Ok(tools::HostCancelOutcome::StaleOrIdle),
        }
    }

    pub async fn cancel_subagent_turn(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<tools::HostCancelOutcome, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager
                .cancel_agent_turn(root_session_id, target_session_id, expected_turn_id)
                .await;
        }
        match &self.control {
            Some(control) => {
                control
                    .cancel_subagent_turn(root_session_id, target_session_id, expected_turn_id)
                    .await
            }
            None => Err(SubagentError::Runtime(
                "agent tree manager unavailable".into(),
            )),
        }
    }

    pub async fn submit_subagent_user_message(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        text: String,
        image_spans: Vec<protocol::ImageSpan>,
        expected_running_turn_id: Option<&str>,
    ) -> Result<tools::SubagentUserSubmitOutcome, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager
                .submit_user_message(
                    root_session_id,
                    target_session_id,
                    text,
                    image_spans,
                    expected_running_turn_id,
                )
                .await;
        }
        match &self.control {
            Some(control) => {
                control
                    .submit_subagent_user_message(
                        root_session_id,
                        target_session_id,
                        text,
                        image_spans,
                        expected_running_turn_id,
                    )
                    .await
            }
            None => Err(SubagentError::Runtime(
                "agent tree manager unavailable".into(),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_subagent_user_skill(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        skill_name: &str,
        args: String,
        original_input: String,
        expected_running_turn_id: Option<&str>,
    ) -> Result<tools::SubagentUserSubmitOutcome, SubagentError> {
        self.submit_subagent_skill_input(
            root_session_id,
            target_session_id,
            tools::SubagentSkillInput {
                name: skill_name.into(),
                args,
                original_input,
                image_spans: Vec::new(),
            },
            expected_running_turn_id,
        )
        .await
    }

    pub async fn submit_subagent_skill_input(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        input: tools::SubagentSkillInput,
        expected_turn_id: Option<&str>,
    ) -> Result<tools::SubagentUserSubmitOutcome, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager
                .submit_user_skill_input(
                    root_session_id,
                    target_session_id,
                    input,
                    expected_turn_id,
                )
                .await;
        }
        self.control
            .as_ref()
            .ok_or_else(|| SubagentError::Runtime("agent tree manager unavailable".into()))?
            .submit_subagent_skill_input(
                root_session_id,
                target_session_id,
                input,
                expected_turn_id,
            )
            .await
    }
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
    /// Subscribe before submitting the prompt. The actor settles this before
    /// the prompt reply, including a None receipt for an empty report.
    pub fn subscribe_turn_report(
        &self,
        prompt_id: &str,
    ) -> oneshot::Receiver<Option<Arc<protocol::BackgroundTaskReport>>> {
        let (tx, rx) = oneshot::channel();
        if let Some(events) = &self.events {
            events.subscribe_report(prompt_id, tx);
        }
        rx
    }

    /// Call only after the prompt has settled. This timeout never limits sampling.
    pub async fn receive_turn_report(
        &self,
        rx: oneshot::Receiver<Option<Arc<protocol::BackgroundTaskReport>>>,
    ) -> Result<Option<Arc<protocol::BackgroundTaskReport>>, String> {
        self.receipt(rx, "turn report", false).await
    }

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
        #[cfg(any(test, feature = "test-support"))]
        let cleanup_timeout_nanos = Arc::new(AtomicU64::new(
            DEFAULT_HANDLE_CLEANUP_TIMEOUT.as_nanos() as u64,
        ));
        let cleanup_coordinator = TreeCleanupCoordinator::new(
            cmd_tx.clone(),
            session_path.clone(),
            #[cfg(any(test, feature = "test-support"))]
            Arc::clone(&cleanup_timeout_nanos),
            #[cfg(not(any(test, feature = "test-support")))]
            Arc::new(AtomicU64::new(
                DEFAULT_HANDLE_CLEANUP_TIMEOUT.as_nanos() as u64
            )),
        );
        Self {
            cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            session_id,
            cwd,
            session_path,
            permission,
            policy: SessionPolicy::default(),
            request_surfaces: Weak::new(),
            extensions: ExtensionOps::disabled(),
            bridge: None,
            chat: None,
            #[cfg(any(test, feature = "test-support"))]
            turn_hooks: super::TurnTestHooks::default(),
            live_route: None,
            effort_auto: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            actor_hooks: super::ActorTestHooks::default(),
            events: None,
            rewind: None,
            subagents_enabled: true,
            hub: SessionHub::new(),
            cleanup_coordinator,
            receipt_timeout_nanos,
            #[cfg(any(test, feature = "test-support"))]
            cleanup_timeout_nanos,
            changes: None,
            changes_keepalive: Mutex::new(Vec::new()),
            turn_gate: Arc::new(()),
            budget: None,
            discovery_files: None,
            workspace: None,
            authorized_workspace: None,
            workspace_trust_source: None,
            tasks_coordinator: Arc::new(Mutex::new(super::SessionTaskCoordinator::new())),
            live_root_policy: None,
            caller_taint: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            role_catalog: super::TurnCtx::idle_role_catalog(),
        }
    }

    pub(crate) fn with_auto_context(
        mut self,
        tandrio_home: Option<PathBuf>,
        protected_skill_roots: Vec<PathBuf>,
        repo_root: Option<PathBuf>,
        auto_title_enabled: bool,
    ) -> Self {
        self.tandrio_home = tandrio_home;
        self.protected_skill_roots = protected_skill_roots;
        self.repo_root = repo_root;
        self.auto_title_enabled = auto_title_enabled;
        self
    }

    pub fn tandrio_home(&self) -> Option<&Path> {
        self.tandrio_home.as_deref()
    }

    pub fn protected_skill_roots(&self) -> &[PathBuf] {
        &self.protected_skill_roots
    }

    pub fn repo_root(&self) -> Option<&Path> {
        self.repo_root.as_deref()
    }

    pub fn auto_title_enabled(&self) -> bool {
        self.auto_title_enabled
    }

    pub(crate) fn with_workspace(mut self, workspace: protocol::WorkspaceIdentity) -> Self {
        self.workspace = Some(workspace);
        self
    }

    pub(crate) fn with_budget(mut self, budget: Arc<protocol::ContentBudget>) -> Self {
        self.budget = Some(budget);
        self
    }

    pub(crate) fn with_authorized_workspace(
        mut self,
        workspace: protocol::WorkspaceIdentity,
    ) -> Self {
        self.authorized_workspace = Some(workspace);
        self
    }

    pub(crate) fn with_workspace_trust_source(
        mut self,
        source: Option<Arc<dyn crate::host::WorkspaceTrustSource>>,
    ) -> Self {
        self.workspace_trust_source = source;
        self
    }

    pub(crate) fn with_discovery_files(mut self, files: Arc<dyn tools::FileBackend>) -> Self {
        self.discovery_files = Some(files);
        self
    }

    pub fn cleanup_coordinator(&self) -> &Arc<TreeCleanupCoordinator> {
        &self.cleanup_coordinator
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_receipt_timeout(mut self, timeout: Duration) -> Self {
        self.set_receipt_timeout(timeout);
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_receipt_timeout(&mut self, timeout: Duration) {
        self.set_receipt_timeout_for_test(timeout);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_receipt_timeout_for_test(&self, timeout: Duration) {
        let nanos = timeout.as_nanos().min(u64::MAX as u128) as u64;
        self.receipt_timeout_nanos.store(nanos, Ordering::Release);
        self.cleanup_timeout_nanos.store(nanos, Ordering::Release);
    }

    /// Time allowed for missing acknowledgements once an operation settles.
    pub fn receipt_timeout(&self) -> Duration {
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

    pub fn changes_ledger(&self) -> Option<Arc<super::ChangesLedger>> {
        self.changes.clone()
    }

    pub fn subscribe_turn_diff(&self) -> tokio::sync::watch::Receiver<tools::TurnDiffSnapshot> {
        self.changes
            .as_ref()
            .map(|ledger| ledger.subscribe_turn_diff())
            .unwrap_or_else(|| {
                tokio::sync::watch::channel(tools::TurnDiffSnapshot {
                    parent_session_id: self.session_id.clone(),
                    turn_id: None,
                    revision: 0,
                    availability: tools::ChangesAvailability::Unavailable,
                    files: Vec::new(),
                })
                .1
            })
    }

    pub fn tool_bridge(&self) -> Option<Arc<tools::ToolBridge>> {
        self.bridge.clone()
    }

    pub fn shell_state_owner(&self) -> Option<usize> {
        self.bridge
            .as_ref()
            .map(|bridge| bridge.shell_state_owner())
    }

    pub fn turn_gate_id(&self) -> usize {
        Arc::as_ptr(&self.turn_gate) as usize
    }

    pub fn files_addr(&self) -> Option<usize> {
        self.bridge.as_ref().and_then(|bridge| bridge.files_addr())
    }

    pub fn commands_addr(&self) -> Option<usize> {
        self.bridge.as_ref().map(|bridge| bridge.commands_addr())
    }

    pub fn registry_addr(&self) -> Option<usize> {
        self.bridge
            .as_ref()
            .map(|bridge| Arc::as_ptr(bridge) as *const () as usize)
    }

    pub fn budget_addr(&self) -> Option<usize> {
        self.budget
            .as_ref()
            .map(|budget| Arc::as_ptr(budget) as *const () as usize)
    }

    pub fn inheritance(&self) -> Option<crate::SessionInheritance> {
        let bridge = self.bridge.as_ref()?;
        let files = bridge.files()?;
        let discovery_files = self
            .discovery_files
            .clone()
            .unwrap_or_else(|| Arc::clone(&files));
        let backends = crate::ToolBackends {
            files,
            commands: bridge.commands(),
            discovery_files,
        };
        let workspace = self.workspace.clone().or_else(|| {
            protocol::WorkspaceIdentity::new(
                "inherited".into(),
                self.cwd.clone(),
                self.policy.writable_roots.clone(),
            )
            .ok()
        })?;
        Some(crate::SessionInheritance {
            workspace,
            authorized_workspace: self.authorized_workspace.clone(),
            backends,
            native_shell_files: bridge.native_shell_files().cloned(),
            budget: self.budget.clone(),
            discovery: self.extensions.discovery_source(),
            interaction: bridge.interaction(),
        })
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

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_turn_test_hooks(mut self, hooks: super::TurnTestHooks) -> Self {
        self.turn_hooks = hooks;
        self
    }

    /// One-shot integration fixture barrier at the actual receipt producer.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_steer_resolve_test_hold(
        &self,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        *self
            .hub
            .steer_resolve_hold
            .lock()
            .expect("steer resolve hold") = Some((started, release));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn hold_input_closed(&self, hold: super::InputClosedHold) {
        *self.turn_hooks.input_closed.lock().unwrap() = Some(hold);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_steer_attachment_hold(&self, hold: ContextSnapshotReadHold) {
        *self.turn_hooks.steer_attachment_hold.lock().unwrap() = Some(hold);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_inject_test_pause(&self, pause: Option<InjectTestPause>) {
        *self.turn_hooks.inject_pause.lock().expect("inject pause") = pause;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_context_snapshot_read_hold(&self, hold: Option<ContextSnapshotReadHold>) {
        *self
            .turn_hooks
            .context_snapshot_read_hold
            .lock()
            .expect("context snapshot read hold") = hold;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_rewind_test_hold(&self, hold: Option<RewindTestHold>) {
        *self
            .turn_hooks
            .rewind_test_hold
            .lock()
            .expect("rewind hold") = hold;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_rewind_recheck_hold(&self, hold: Option<RewindRecheckHold>) {
        if let Some(rewind) = &self.rewind {
            rewind.set_recheck_hold(hold);
        }
    }

    pub(crate) fn rewind_state(&self) -> Option<Arc<RewindState>> {
        self.rewind.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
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

    pub(crate) fn with_effort_auto(mut self, effort_auto: Arc<AtomicBool>) -> Self {
        self.effort_auto = effort_auto;
        self
    }

    pub fn effort_auto(&self) -> bool {
        self.effort_auto.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_actor_test_hooks(mut self, hooks: super::ActorTestHooks) -> Self {
        self.actor_hooks = hooks;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_shutdown_test_hold(&self, hold: Option<ShutdownTestHold>) {
        *self
            .actor_hooks
            .shutdown_test_hold
            .lock()
            .expect("shutdown hold") = hold;
        self.actor_hooks
            .shutdown_hold_epoch
            .fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn shutdown_test_hold_clearer(&self) -> Arc<dyn Fn() + Send + Sync> {
        let hold = Arc::clone(&self.actor_hooks.shutdown_test_hold);
        let epoch = Arc::clone(&self.actor_hooks.shutdown_hold_epoch);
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_subagent_taint_test_hold(&self, hold: Option<SubagentTaintTestHold>) {
        *self
            .actor_hooks
            .subagent_taint_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hold;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_subagent_accept_send_hold(&self, hold: Option<SubagentAcceptSendHold>) {
        *self
            .actor_hooks
            .accept_send_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hold;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_next_route_endpoint_unconfirmed_for_test(&self) {
        self.actor_hooks
            .fail_next_route_endpoint_unconfirmed
            .store(true, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_next_route_preview_stale_for_test(&self) {
        self.actor_hooks
            .fail_next_route_preview_stale
            .store(true, Ordering::SeqCst);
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

    pub fn subagent_control(&self) -> Option<Arc<dyn AgentControl>> {
        self.agent_control()
    }

    pub fn subagent_host(&self) -> SubagentHostHandle {
        SubagentHostHandle {
            cleanup_coordinator: Arc::clone(&self.cleanup_coordinator),
            control: self.agent_control(),
        }
    }

    pub async fn shutdown_subagents(&self) -> Result<(), SubagentError> {
        self.cleanup_coordinator.shutdown_subagents().await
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

    /// Close one completed child by its exact native session ID. This trusted
    /// UI operation is deliberately absent from the model's AgentControl.
    pub async fn close_completed_subagent(
        &self,
        session_id: &str,
    ) -> Result<TreeCleanupReport, SubagentError> {
        let manager = self
            .cleanup_coordinator
            .manager()
            .filter(|manager| manager.root_session_id() == self.session_id)
            .ok_or_else(|| {
                SubagentError::InvalidArguments("root session control required".into())
            })?;
        manager.close_completed_subagent(session_id).await
    }

    pub async fn terminate_agent(
        &self,
        target_path: &str,
    ) -> Result<TreeCleanupReport, SubagentError> {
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

    /// Trusted host cancellation with owner, terminal cause and cleanup per task.
    pub async fn cancel_subagent_turn_with_report(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: &str,
    ) -> Result<(tools::HostCancelOutcome, Vec<TaskRecordSnapshot>), SubagentError> {
        self.subagent_host()
            .cancel_subagent_turn_with_report(root_session_id, target_session_id, expected_turn_id)
            .await
    }

    pub async fn cancel_subagent_turn(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<tools::HostCancelOutcome, SubagentError> {
        self.subagent_host()
            .cancel_subagent_turn(root_session_id, target_session_id, expected_turn_id)
            .await
    }

    pub async fn submit_subagent_user_message(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        text: String,
        image_spans: Vec<protocol::ImageSpan>,
        expected_running_turn_id: Option<&str>,
    ) -> Result<tools::SubagentUserSubmitOutcome, SubagentError> {
        self.subagent_host()
            .submit_subagent_user_message(
                root_session_id,
                target_session_id,
                text,
                image_spans,
                expected_running_turn_id,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_subagent_user_skill(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        skill_name: &str,
        args: String,
        original_input: String,
        expected_running_turn_id: Option<&str>,
    ) -> Result<tools::SubagentUserSubmitOutcome, SubagentError> {
        self.subagent_host()
            .submit_subagent_user_skill(
                root_session_id,
                target_session_id,
                skill_name,
                args,
                original_input,
                expected_running_turn_id,
            )
            .await
    }

    pub async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
        if let Some(manager) = self.cleanup_coordinator.manager() {
            return manager.list_tree_tasks().await;
        }
        match self.agent_control() {
            Some(control) => control.list_tree_tasks().await,
            None => self.list_tasks().await.map_err(SubagentError::Runtime),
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

    #[cfg(feature = "test-local-accepted")]
    pub async fn inspect_local_accepted(&self) -> Result<super::LocalAcceptedSnapshot, String> {
        self.inspect_local_accepted_with_exit(None).await
    }

    #[cfg(feature = "test-local-accepted")]
    pub async fn inspect_local_accepted_with_exit(
        &self,
        exit_probe: Option<oneshot::Sender<()>>,
    ) -> Result<super::LocalAcceptedSnapshot, String> {
        let (respond_to, response) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::InspectLocalAccepted {
                respond_to,
                exit_probe,
                finish_pause: None,
            })
            .map_err(|_| "session actor closed".to_owned())?;
        response
            .await
            .map_err(|_| "session actor dropped probe".to_owned())
    }

    #[cfg(feature = "test-local-accepted")]
    pub async fn pause_local_finish_for_test(
        &self,
        prompt_id: String,
        before_text: bool,
    ) -> Result<(oneshot::Receiver<bool>, std::sync::mpsc::Sender<()>), String> {
        let (reached, signal) = oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let (respond_to, response) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::InspectLocalAccepted {
                respond_to,
                exit_probe: None,
                finish_pause: Some(super::commands::LocalFinishPause {
                    prompt_id,
                    before_text,
                    reached,
                    resume: std::sync::Mutex::new(wait),
                }),
            })
            .map_err(|_| "session actor closed".to_owned())?;
        response
            .await
            .map_err(|_| "session actor dropped probe".to_owned())?;
        Ok((signal, resume))
    }

    pub fn actor_exit_probe(&self) -> ActorExitProbe {
        ActorExitProbe {
            cmd_tx: self.cmd_tx.clone(),
        }
    }
    /// Integration-test producer access; no receiver is created and the current
    /// event provenance is frozen in the returned sender.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn frozen_event_sender_for_test(&self) -> Option<SessionEventSender> {
        self.events.as_ref()?.frozen_test_sender()
    }

    /// Wait for the consumer to retire the previously accepted output prefix.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn wait_for_output_barrier_for_test(&self) -> Result<(), &'static str> {
        let events = self.events.as_ref().ok_or("no session event stream")?;
        let budget = events.budget().ok_or("no event budget")?;
        let (receipt, waiter) = super::events::OutputBarrierReceipt::channel(Some(&budget))
            .map_err(|_| "output barrier budget exhausted")?;
        events
            .send(super::SessionEvent::OutputBarrier { receipt })
            .map_err(|_| "output barrier rejected")?;
        waiter
            .wait_for_refund_for_test()
            .await
            .map_err(|_| "output barrier abandoned")
    }

    pub fn processing_admission(&self) -> Option<Arc<super::EventProcessingAdmission>> {
        self.events.as_ref()?.processing_admission()
    }
    pub fn pending_event_content_bytes(&self) -> usize {
        self.events
            .as_ref()
            .map(|events| events.pending_content_bytes())
            .unwrap_or(0)
    }

    /// Summarize persisted checkpoints once for the rewind picker.
    pub async fn rewind_preview(&self) -> Result<super::RewindPreview, String> {
        let mut preview = match &self.rewind {
            Some(state) => state.preview().await?,
            None => super::RewindPreview::default(),
        };
        if let Some(tasks) = self.tasks() {
            preview.active_tasks = Some(Arc::new(move || tasks.has_active_tasks()));
        }
        Ok(preview)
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
        running_tasks_from_bridge(self.bridge.as_deref())
    }

    /// Initial (owner session, task) identities for an observer of child task events.
    pub fn running_descendant_task_ids(&self) -> HashSet<(String, String)> {
        self.cleanup_coordinator
            .manager()
            .map(|manager| manager.running_descendant_task_ids())
            .unwrap_or_default()
    }

    pub fn tasks(&self) -> Option<Arc<tools::TaskRegistry>> {
        self.bridge.as_ref().map(|bridge| bridge.tasks.clone())
    }

    /// Ordinary prompt with a durable client-content receipt.
    ///
    /// Sampling starts only after `accepted` resolves to [`chat::PromptAccepted`].
    pub fn prompt_client(
        &self,
        prompt_id: String,
        text: String,
        submission: ClientSubmission,
    ) -> Result<ClientPromptReceipts, String> {
        self.prompt_client_with_images(prompt_id, text, Vec::new(), submission)
    }

    pub fn prompt_client_with_images(
        &self,
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        submission: ClientSubmission,
    ) -> Result<ClientPromptReceipts, String> {
        let (accepted_tx, accepted) = oneshot::channel();
        let (done_tx, completion) = oneshot::channel();
        if let Err(error) = self.cmd_tx.send(SessionCommand::Prompt {
            prompt_id,
            text,
            image_spans,
            route: FollowUpRoute::Queue,
            respond_to: done_tx,
            accepted_to: Some(accepted_tx),
            client_submission: Some(submission),
        }) {
            if let SessionCommand::Prompt {
                client_submission: Some(submission),
                ..
            } = error.0
            {
                let rejection = submission.reject();
                if rejection == chat::PromptInsertError::NotInsertedCleanupUnconfirmed {
                    return Err(rejection.to_string());
                }
            }
            return Err("session actor closed".to_string());
        }
        Ok((accepted, completion))
    }

    /// Start a read-only query. After acceptance the caller must finish and
    /// release it through the same write barriers as a persisted local command.
    pub fn start_local_query(
        &self,
        prompt_id: String,
        text: String,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        let (respond_to, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::StartLocalQuery {
                prompt_id,
                text,
                cancel,
                respond_to,
            })
            .map_err(|_| "session actor closed".to_string())?;
        Ok(rx)
    }

    /// Insert a client user without starting the sampler. The receipt is the real sidecar id.
    pub fn insert_local_client(
        &self,
        prompt_id: String,
        text: String,
        submission: ClientSubmission,
    ) -> Result<oneshot::Receiver<Result<chat::PromptAccepted, chat::PromptInsertError>>, String>
    {
        let (accepted_tx, accepted) = oneshot::channel();
        if let Err(error) = self.cmd_tx.send(SessionCommand::InsertLocal {
            prompt_id,
            text,
            image_spans: Vec::new(),
            client_submission: Some(submission),
            accepted_to: accepted_tx,
        }) {
            if let SessionCommand::InsertLocal {
                client_submission: Some(submission),
                ..
            } = error.0
            {
                let rejection = submission.reject();
                if rejection == chat::PromptInsertError::NotInsertedCleanupUnconfirmed {
                    return Err(rejection.to_string());
                }
            }
            return Err("session actor closed".to_string());
        }
        Ok(accepted)
    }

    pub fn finish_local(
        &self,
        prompt_id: String,
        reply: String,
    ) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::FinishLocal {
                prompt_id,
                reply,
                respond_to: tx,
            })
            .map_err(|_| "session actor closed".to_string())?;
        Ok(rx)
    }

    pub fn release_local(&self, prompt_id: String, start_next: bool) {
        let _ = self.cmd_tx.send(SessionCommand::ReleaseLocal {
            prompt_id,
            start_next,
        });
    }

    pub fn running_turn(&self) -> Option<super::TurnKey> {
        self.hub.admission.running_key()
    }

    pub fn queued_previews(&self) -> Arc<super::QueuePreviews> {
        self.hub
            .queue_preview
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub async fn kill_task(&self, id: &str) -> tools::KillOutcome {
        match self.bridge.as_ref() {
            Some(bridge) => bridge.tasks.kill(id).await,
            None => tools::KillOutcome::NotFound,
        }
    }

    pub fn submit_prompt(&self, text: String) -> Result<SubmittedPrompt, String> {
        self.submit_prompt_with_id(uuid::Uuid::now_v7().to_string(), text)
    }

    /// Internal submit boundary for callers that must fund ID-specific cleanup
    /// before a child actor can accept the command.
    pub(crate) fn submit_prompt_with_id(
        &self,
        prompt_id: String,
        text: String,
    ) -> Result<SubmittedPrompt, String> {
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
        self.hub.cancel_immediate_turn();
        self.cleanup_coordinator.shutdown_tree_with_report().await
    }

    /// Whether the root session has confirmed shutdown, independently of descendant cleanup.
    pub fn is_root_shutdown_confirmed(&self) -> bool {
        self.cleanup_coordinator.is_root_confirmed()
    }

    /// Retire the session and its history writer. The caller waits for a
    /// bounded report, while cleanup retries until the writer can safely close.
    pub async fn retire(&self) -> Result<TreeCleanupReport, String> {
        self.hub.cancel_immediate_turn();
        self.cleanup_coordinator.retire().await
    }

    // Keep the fixture's directory alive until the actor and history writer exit.
    #[cfg(test)]
    pub(crate) async fn assert_clean_retirement(&self) {
        let report = self.retire().await.unwrap();
        assert!(report.is_clean(), "{report:?}");
    }

    pub async fn shutdown_with_report(&self) -> Result<tools::ShutdownCleanupReport, String> {
        self.hub.cancel_immediate_turn();
        self.cleanup_coordinator.shutdown_with_report().await
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.hub.cancel_immediate_turn();
        self.cleanup_coordinator.shutdown().await
    }

    pub async fn list_tasks(&self) -> Result<Vec<tools::TaskRecordSnapshot>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ListTasks { respond_to: tx })
            .map_err(|_| "session actor closed".to_string())?;
        self.receipt(rx, "list_tasks", false).await?
    }

    /// Build an owned, read-only task-list query for a supervised background job.
    /// Uses the same actor route and receipt deadline as `list_tasks`, without
    /// transferring the session's event receiver or residency ownership.
    pub fn list_tasks_query(
        &self,
    ) -> impl Future<Output = Result<Vec<tools::TaskRecordSnapshot>, String>> + Send + 'static {
        let cmd_tx = self.cmd_tx.clone();
        let receipt_timeout = self.receipt_timeout();
        async move {
            let (tx, rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::ListTasks { respond_to: tx })
                .map_err(|_| "session actor closed".to_string())?;
            await_receipt(rx, receipt_timeout, "list_tasks").await?
        }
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
            cwd: self.cwd.clone(),
            workspace: self
                .workspace()
                .cloned()
                .or_else(|| self.inheritance().map(|i| i.workspace)),
            request_surfaces: self.request_surfaces.clone(),
            cmd_tx: self.cmd_tx.clone(),
            session_id: self.session_id.clone(),
            session_path: self.session_path.clone(),
            extensions: self.extensions.clone(),
            bridge: self.bridge.as_ref().map(Arc::downgrade).unwrap_or_default(),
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
            *live
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = policy;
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

    pub(crate) fn with_role_catalog(
        mut self,
        role_catalog: Arc<std::sync::RwLock<agent::RoleCatalog>>,
    ) -> Self {
        self.role_catalog = role_catalog;
        self
    }

    pub fn role_catalog(&self) -> Arc<std::sync::RwLock<agent::RoleCatalog>> {
        Arc::clone(&self.role_catalog)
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_agent_control(mut self, control: Arc<dyn AgentControl>) -> Self {
        let mut bridge = ToolBridge::mvp();
        bridge.register_agents(control, tools::WaitBounds::default());
        self.bridge = Some(Arc::new(bridge));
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
        match &cmd {
            SessionCommand::Cancel { .. } => self.hub.cancel_immediate_turn_for_user_cancel(),
            SessionCommand::CancelForShutdown { .. }
            | SessionCommand::Shutdown
            | SessionCommand::ConfirmShutdown { .. }
            | SessionCommand::ConfirmShutdownWithReport { .. } => {
                self.hub.cancel_immediate_turn();
            }
            _ => {}
        }
        let _ = self.cmd_tx.send(cmd);
    }

    pub(crate) fn cancel_immediate_turn(&self) {
        self.hub.cancel_immediate_turn();
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn immediate_turn_cancelled_for_test(&self) -> bool {
        self.hub.immediate_turn_cancelled()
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

    /// Bound logical workspace identity for this session, if confirmed.
    pub fn workspace(&self) -> Option<&protocol::WorkspaceIdentity> {
        self.authorized_workspace
            .as_ref()
            .or(self.workspace.as_ref())
    }

    /// Configured permission mode from the session's permission handle.
    pub fn configured_permission_mode(&self) -> super::PermissionMode {
        super::PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        )
    }

    /// All roots checked for trust, including additional writable directories.
    pub fn trust_workspace(&self) -> Option<&protocol::WorkspaceIdentity> {
        self.workspace.as_ref()
    }

    /// Resolve current workspace trust for this session's bound workspace.
    pub async fn workspace_trust(&self) -> crate::host::WorkspaceTrust {
        let Some(source) = self.workspace_trust_source.as_ref() else {
            return crate::host::WorkspaceTrust::Trusted;
        };
        match self.trust_workspace() {
            Some(workspace) => source.resolve(workspace).await,
            None => crate::host::WorkspaceTrust::Unknown,
        }
    }

    pub(crate) fn effective_permission_refresher(&self) -> EffectivePermissionRefresher {
        EffectivePermissionRefresher {
            session_id: self.session_id.clone(),
            permission: Arc::clone(&self.permission),
            events: self.events.clone(),
            workspace: self.workspace.clone(),
            workspace_trust_source: self.workspace_trust_source.clone(),
        }
    }

    /// Refresh trust and publish an effective permission mode event if the mode/trust changed.
    pub async fn refresh_effective_permission_mode(
        &self,
    ) -> (
        super::PermissionMode,
        super::PermissionMode,
        crate::host::WorkspaceTrust,
    ) {
        let result = self.effective_permission_refresher().refresh().await;
        if let Some(manager) = self.cleanup_coordinator.manager() {
            for child in manager.live_child_permission_refreshers(&self.session_id) {
                let _ = child.refresh().await;
            }
        }
        result
    }

    pub fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
}

pub(crate) struct EffectivePermissionRefresher {
    session_id: String,
    permission: Arc<dyn PermissionHandle>,
    events: Option<super::WeakSessionEventSender>,
    workspace: Option<protocol::WorkspaceIdentity>,
    workspace_trust_source: Option<Arc<dyn crate::host::WorkspaceTrustSource>>,
}

impl EffectivePermissionRefresher {
    pub(crate) async fn refresh(
        &self,
    ) -> (
        super::PermissionMode,
        super::PermissionMode,
        crate::host::WorkspaceTrust,
    ) {
        let trust = match (&self.workspace_trust_source, &self.workspace) {
            (None, _) => crate::host::WorkspaceTrust::Trusted,
            (Some(source), Some(workspace)) => source.resolve(workspace).await,
            (Some(_), None) => crate::host::WorkspaceTrust::Unknown,
        };
        let configured = super::PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        );
        let effective = configured.effective_for_trust(trust);
        if self.workspace_trust_source.is_some() {
            if let Some(events) = self.events.as_ref() {
                events.publish_effective_permission_if_changed(
                    &self.session_id,
                    self.workspace.as_ref(),
                    configured,
                    trust,
                );
            }
        }
        (configured, effective, trust)
    }
}

impl SessionHandle {
    pub fn session_path(&self) -> PathBuf {
        self.session_path.clone()
    }

    pub fn image_store(&self) -> Option<Arc<chat::SessionImageStore>> {
        match self.chat.as_ref() {
            Some(chat) => chat.image_store(),
            None => None,
        }
    }

    pub async fn items(&self) -> Result<chat::HistorySnapshot, String> {
        fetch_items(&self.cmd_tx, self.receipt_timeout()).await
    }

    pub async fn append_agent_message(
        &self,
        message: protocol::AgentMessageDraft,
    ) -> Result<protocol::AgentMessageReceipt, String> {
        append_agent_message_on_chat(self.chat.as_ref(), message).await
    }

    pub async fn items_owned(&self) -> Result<chat::HistorySnapshot, String> {
        self.items().await
    }

    pub async fn rewind_history(&self) -> Result<chat::HistorySnapshot, String> {
        if let Some(chat) = &self.chat {
            return chat.rewind_history().await.map_err(|err| err.to_string());
        }
        self.items().await
    }

    pub async fn replay_history_bundle(&self) -> Result<chat::ReplayHistoryBundle, String> {
        if let Some(chat) = &self.chat {
            return chat
                .replay_history_bundle()
                .await
                .map_err(|err| err.to_string());
        }
        let items = self.items().await?;
        Ok(chat::ReplayHistoryBundle {
            items,
            is_v4: false,
            tool_batches: Vec::new(),
            tool_result_bindings: Vec::new(),
        })
    }

    /// Resolve a persisted native execution ID in the requested history generation.
    pub async fn prompt_index_for_turn(
        &self,
        prompt_id: &str,
        epoch: u64,
    ) -> Result<Option<u64>, String> {
        match &self.chat {
            Some(chat) => chat
                .prompt_index_for_turn(prompt_id, epoch)
                .await
                .map_err(|error| error.to_string()),
            None => Ok(None),
        }
    }

    /// The committed history generation used to invalidate display replay after rewind.
    pub async fn seal_uncertain_receipt(&self) -> Result<(), chat::PromptInsertError> {
        match &self.chat {
            Some(chat) => chat.seal_uncertain_receipt().await,
            None => Ok(()),
        }
    }

    pub async fn history_epoch(&self) -> Result<u64, String> {
        match &self.chat {
            Some(chat) => chat
                .history_epoch()
                .await
                .map_err(|error| error.to_string()),
            None => Ok(0),
        }
    }

    pub async fn client_message_sequence(&self) -> Result<u64, String> {
        match &self.chat {
            Some(chat) => chat
                .client_message_sequence()
                .await
                .map_err(|error| error.to_string()),
            None => Ok(0),
        }
    }

    pub async fn replay_allocation_bound(&self, limit: usize) -> Result<usize, String> {
        match &self.chat {
            Some(chat) => chat
                .replay_allocation_bound(limit)
                .await
                .map_err(|error| error.to_string()),
            None => Err("history snapshot unavailable".into()),
        }
    }

    /// Capture the real actor owner; the snapshot barrier holds its safe point.
    pub fn fork_handle(&self) -> Result<crate::fork::ForkHandle, String> {
        Ok(crate::fork::ForkHandle {
            path: self.session_path.clone(),
            cmd: self.cmd_tx.clone(),
            chat: self
                .chat
                .clone()
                .ok_or_else(|| "persistent history unavailable".to_string())?,
            children: self.subagent_control(),
        })
    }
    pub async fn fork_history(
        &self,
        transactions: chat::SessionTransactions,
        target: chat::SessionDescriptor,
    ) -> Result<chat::ForkedSession, String> {
        self.fork_handle()?.fork_history(transactions, target).await
    }

    pub async fn prepare_delete(&self) -> Result<chat::DeleteGuard, String> {
        self.chat
            .as_ref()
            .ok_or_else(|| "persistent history unavailable".to_string())?
            .prepare_delete()
            .await
            .map_err(|e| e.to_string())
    }

    pub fn hold_residency(&self, lease: protocol::ContentReservation) {
        let mut residency = self
            .cleanup_coordinator
            .residency
            .lock()
            .expect("residency");
        // A second attachment refers to the same real actor, not a new slot.
        // Never replace and prematurely release its original owner lease.
        if residency.0.is_none() {
            residency.0 = Some(lease);
        }
    }
    pub async fn shutdown_history(&self) -> Result<(), String> {
        self.cleanup_coordinator.shutdown_history().await
    }

    pub fn prepare_native_assistant(
        &self,
        text: &str,
        budget: &Arc<protocol::ContentBudget>,
    ) -> chat::ChatResult<chat::NativeAppendRequest> {
        self.chat
            .as_ref()
            .ok_or(chat::ChatError::ActorClosed)?
            .prepare_native_assistant(text, budget)
    }

    pub fn prepare_native_assistant_display(
        &self,
        text: &str,
        display: &protocol::NativeAssistantDisplay,
        budget: &Arc<protocol::ContentBudget>,
    ) -> chat::ChatResult<chat::NativeAppendRequest> {
        self.chat
            .as_ref()
            .ok_or(chat::ChatError::ActorClosed)?
            .prepare_native_assistant_display(text, display, budget)
    }

    pub async fn push_item(&self, item: protocol::ConversationItem) -> Result<(), String> {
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

    pub async fn submit_config(
        &self,
        change: super::SessionConfigChange,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<super::CommittedConfig, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SubmitConfig {
            change,
            cancel: cancel.clone(),
            respond_to: tx,
        });
        tokio::select! {
            result = rx => result.map_err(|_| "session actor closed".to_string())?,
            _ = cancel.cancelled() => Err("cancelled".into()),
        }
    }

    pub async fn config_snapshot(&self) -> Result<super::CommittedConfig, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReadConfig { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())
    }

    /// Whether the actor still requires a confirmed route before accepting sampling.
    /// The caller can service input and cancellation while waiting for the reply.
    pub fn sampling_blocked(&self) -> oneshot::Receiver<bool> {
        let (respond_to, rx) = oneshot::channel();
        self.send(SessionCommand::SamplingBlocked { respond_to });
        rx
    }

    pub async fn context_snapshot(&self) -> Result<super::ContextReport, String> {
        let (respond_to, rx) = oneshot::channel();
        self.send(SessionCommand::ContextSnapshot { respond_to });
        rx.await.map_err(|_| "session actor closed".to_string())?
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
        self.receipt(rx, "replace_routes", false).await?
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
            .await?
    }

    pub async fn set_small_model(
        &self,
        small_model: crate::aux_model::SmallModelRoute,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetSmallModel {
            small_model,
            respond_to: tx,
        });
        self.receipt(rx, "set_small_model", false).await?
    }

    pub async fn set_route(&self, route_name: String, model_id: String) -> Result<(), String> {
        let rx = self.start_set_route(route_name, model_id)?;
        self.receipt(rx, "set_route", false).await??;
        Ok(())
    }

    pub fn start_set_route(
        &self,
        route_name: String,
        model_id: String,
    ) -> Result<oneshot::Receiver<Result<super::RouteChange, String>>, String> {
        let (respond_to, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SetRoute {
                route_name,
                model_id,
                respond_to,
            })
            .map_err(|_| "session actor closed".to_owned())?;
        Ok(rx)
    }

    pub async fn set_effort(&self, level: ThinkingLevel) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetEffort {
            level,
            respond_to: tx,
        });
        self.receipt(rx, "set_effort", false).await?
    }

    pub async fn set_effort_auto(&self, enabled: bool) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetEffortAuto {
            enabled,
            respond_to: tx,
        });
        self.receipt(rx, "set_effort_auto", false).await?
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

    pub fn skills_dirty(&self) -> bool {
        self.extensions.skills_dirty()
    }

    pub async fn preview_fresh_skills(
        &self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<SkillInfo>, String> {
        let (_epoch, catalog) = self.extensions.scan_skills_strict(cancel).await?;
        Ok(catalog.skills().cloned().collect())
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

    #[cfg(test)]
    pub(crate) async fn scan_agents_and_roles_candidate_for_test(
        &self,
        reload_roles: bool,
    ) -> Result<Option<super::reload::AgentsAndRolesCandidate>, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ScanAgentsAndRolesCandidateForTest {
                reload_roles,
                respond_to: tx,
            })
            .is_err()
        {
            return Err("session actor closed".to_string());
        }
        rx.await
            .unwrap_or_else(|_| Err("session actor dropped response".to_string()))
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

    pub fn submit_skill_client(
        &self,
        prompt_id: String,
        name: String,
        args: String,
        original_input: String,
        submission: ClientSubmission,
    ) -> Result<ClientPromptReceipts, String> {
        let (accepted_tx, accepted) = oneshot::channel();
        let (done_tx, done) = oneshot::channel();
        if let Err(error) = self.cmd_tx.send(SessionCommand::SkillClient {
            prompt_id,
            name,
            args,
            original_input,
            image_spans: Vec::new(),
            client_submission: submission,
            accepted_to: accepted_tx,
            respond_to: done_tx,
        }) {
            if let SessionCommand::SkillClient {
                client_submission, ..
            } = error.0
            {
                let rejection = client_submission.reject();
                if rejection == chat::PromptInsertError::NotInsertedCleanupUnconfirmed {
                    return Err(rejection.to_string());
                }
            }
            return Err("session actor closed".to_string());
        }
        Ok((accepted, done))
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

    pub fn submit_reload_resources(&self) -> SubmittedResourcesReload {
        self.submit_reload_resources_with_local_hold(None)
    }

    pub fn submit_reload_resources_with_local_hold(
        &self,
        local_prompt_id: Option<String>,
    ) -> SubmittedResourcesReload {
        let operation_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCommand::ReloadResources {
            operation_id: operation_id.clone(),
            local_prompt_id,
            respond_to: tx,
        };
        if self.cmd_tx.send(cmd).is_err() {
            let (failed_tx, failed_rx) = oneshot::channel();
            let _ = failed_tx.send(Err("session actor closed".into()));
            return SubmittedResourcesReload {
                operation_id,
                completion: failed_rx,
            };
        }
        SubmittedResourcesReload {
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

    #[test]
    fn unconfirmed_residency_keeps_quota_without_leaking_its_budget() {
        let budget = protocol::ContentBudget::new(1, 128);
        let weak = Arc::downgrade(&budget);
        drop(ResidentHold(Some(budget.try_reserve(1, 128).unwrap())));
        assert!(budget.try_reserve(1, 0).is_err());
        assert!(budget.try_reserve(0, 1).is_err());
        drop(budget);
        assert!(
            weak.upgrade().is_none(),
            "unconfirmed lease leaked the budget"
        );
    }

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
