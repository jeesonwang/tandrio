use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat::rewind::CheckpointTaint;
use chat::ChatStateHandle;
use protocol::{ConversationItem, ImageSpan, ToolSpec};
use skills::SkillInfo;
use tokio::sync::{mpsc, oneshot, watch};
use tools::{
    FileOpLock, PermissionHandle, SessionPolicy, SubagentControl, SubagentError, SubagentSnapshot,
    ToolBridge,
};

use protocol::ThinkingLevel;

use super::{
    ExtensionOps, ExtensionSnapshot, FollowUpRoute, ForkSnapshot, InjectTestPause, NoticeBoard,
    NoticePublishHold, ParentInputWatch, RewindRecheckHold, RewindState, RewindTestHold,
    RouteCatalogOrigins, RouteSnapshot, SessionCommand, SessionEventReceiver, SessionEventSender,
    SessionHub, ShutdownTestHold, SubagentAcceptSendHold, SubagentTaintTestHold, SubscribeError,
    TurnOutcome,
};
use crate::subagents::ChildSessionConfig;

pub const DEFAULT_HANDLE_RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_HANDLE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);

const SHUTDOWN_IDLE: u8 = 0;
const SHUTDOWN_STOPPING: u8 = 1;
const SHUTDOWN_STOPPED: u8 = 2;

#[derive(Clone)]
struct ShutdownGate {
    phase: Arc<AtomicU8>,
    result: watch::Sender<Option<Result<tools::ShutdownCleanupReport, String>>>,
    wait: watch::Receiver<Option<Result<tools::ShutdownCleanupReport, String>>>,
}

impl ShutdownGate {
    fn new() -> Self {
        let (result, wait) = watch::channel(None);
        Self {
            phase: Arc::new(AtomicU8::new(SHUTDOWN_IDLE)),
            result,
            wait,
        }
    }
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
    events: Option<super::WeakSessionEventSender>,
    rewind: Option<Arc<RewindState>>,
    subagents_enabled: bool,
    subagent_taint_hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
    accept_send_hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
    hub: SessionHub,
    shutdown_gate: ShutdownGate,
    receipt_timeout: Duration,
    cleanup_timeout: Duration,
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
            events: None,
            rewind: None,
            subagents_enabled: true,
            subagent_taint_hold: Arc::new(Mutex::new(None)),
            accept_send_hold: Arc::new(Mutex::new(None)),
            hub: SessionHub::new(),
            shutdown_gate: ShutdownGate::new(),
            receipt_timeout: DEFAULT_HANDLE_RECEIPT_TIMEOUT,
            cleanup_timeout: DEFAULT_HANDLE_CLEANUP_TIMEOUT,
            changes: None,
            changes_keepalive: Mutex::new(Vec::new()),
            tasks_coordinator: Arc::new(Mutex::new(super::SessionTaskCoordinator::new())),
            live_root_policy: None,
            caller_taint: None,
        }
    }

    pub fn with_receipt_timeout(mut self, timeout: Duration) -> Self {
        self.set_receipt_timeout(timeout);
        self
    }

    pub fn set_receipt_timeout(&mut self, timeout: Duration) {
        self.receipt_timeout = timeout;
        self.cleanup_timeout = timeout;
    }

    async fn receipt<T>(
        &self,
        rx: oneshot::Receiver<T>,
        op: &str,
        cleanup: bool,
    ) -> Result<T, String> {
        let timeout = if cleanup {
            self.cleanup_timeout
        } else {
            self.receipt_timeout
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

    pub fn set_shutdown_test_hold(&self, hold: Option<ShutdownTestHold>) {
        *self.shutdown_test_hold.lock().expect("shutdown hold") = hold;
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
        self.hub = hub;
        self
    }

    pub(crate) fn hub(&self) -> SessionHub {
        self.hub.clone()
    }

    pub(crate) fn notice_board(&self) -> Arc<NoticeBoard> {
        Arc::clone(&self.hub.notices)
    }

    pub(crate) fn parent_input(&self) -> Arc<ParentInputWatch> {
        Arc::clone(&self.hub.parent_input)
    }

    pub fn set_notice_publish_hold(&self, hold: Option<NoticePublishHold>) {
        *self
            .hub
            .notice_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hold;
    }

    pub(crate) fn command_sender(&self) -> mpsc::UnboundedSender<SessionCommand> {
        self.cmd_tx.clone()
    }

    pub(crate) fn event_sender(&self) -> Option<super::WeakSessionEventSender> {
        self.events.clone()
    }

    pub fn subagents_enabled(&self) -> bool {
        self.subagents_enabled
    }

    pub fn subagent_control(&self) -> Option<Arc<dyn SubagentControl>> {
        self.bridge
            .as_ref()
            .and_then(|bridge| bridge.subagent_control())
    }

    pub async fn shutdown_subagents(&self) -> Result<(), SubagentError> {
        match self.subagent_control() {
            Some(control) => control.shutdown().await,
            None => Ok(()),
        }
    }

    pub async fn subagents(&self) -> Result<Vec<SubagentSnapshot>, SubagentError> {
        match self.subagent_control() {
            Some(control) => control.snapshots().await,
            None => Ok(Vec::new()),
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

    pub async fn shutdown_with_report(&self) -> Result<tools::ShutdownCleanupReport, String> {
        match self.shutdown_gate.phase.compare_exchange(
            SHUTDOWN_IDLE,
            SHUTDOWN_STOPPING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                let (tx, rx) = oneshot::channel();
                if self
                    .cmd_tx
                    .send(SessionCommand::ConfirmShutdownWithReport { respond_to: tx })
                    .is_err()
                {
                    let error = "session actor closed before cleanup could be confirmed".to_string();
                    let _ = self
                        .shutdown_gate
                        .result
                        .send(Some(Err(error.clone())));
                    self.shutdown_gate
                        .phase
                        .store(SHUTDOWN_STOPPED, Ordering::SeqCst);
                    return Err(error);
                }
                let result_tx = self.shutdown_gate.result.clone();
                let phase = Arc::clone(&self.shutdown_gate.phase);
                tokio::spawn(async move {
                    let result = rx.await.unwrap_or_else(|_| Err("session actor closed before cleanup could be confirmed".into()));
                    let _ = result_tx.send(Some(result));
                    phase.store(SHUTDOWN_STOPPED, Ordering::SeqCst);
                });
                self.await_shutdown_receipt().await
            }
            Err(_) => self.await_shutdown_receipt().await,
        }
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.shutdown_with_report().await.map(|_| ())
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

    /// Callers that arrive while stopping, or after `STOPPED`, share the
    /// receipt the collector task stored. An empty watch is waited on; `Ok(())`
    /// is not invented for a value that is about to be published.
    async fn await_shutdown_receipt(&self) -> Result<tools::ShutdownCleanupReport, String> {
        let mut wait = self.shutdown_gate.wait.clone();
        let timeout = self.cleanup_timeout;
        tokio::time::timeout(timeout, async {
            loop {
                if let Some(result) = wait.borrow().clone() { return result; }
                if wait.changed().await.is_err() { return Err("session actor closed".to_string()); }
            }
        }).await.map_err(|_| format!("session actor timed out waiting for shutdown_with_report receipt after {timeout:?}"))?
    }

    pub async fn snapshot_for_subagent(&self) -> Result<ChildSessionConfig, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SnapshotForSubagent { respond_to: tx })
            .map_err(|_| "session actor closed".to_string())?;
        self.receipt(rx, "snapshot_for_subagent", false).await?
    }

    pub async fn snapshot_for_fork(&self) -> Result<ForkSnapshot, String> {
        fetch_snapshot_for_fork(&self.cmd_tx, self.receipt_timeout).await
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
            self.receipt_timeout,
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
            hub: self.hub.clone(),
            receipt_timeout: self.receipt_timeout,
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
        fetch_items(&self.cmd_tx, self.receipt_timeout).await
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
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::Delete { respond_to: tx });
        self.receipt(rx, "delete", true).await?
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
