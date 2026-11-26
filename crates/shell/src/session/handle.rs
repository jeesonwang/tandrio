use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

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

use super::client_prompt::ClientSubmission;
use super::{
    ExtensionOps, ExtensionSnapshot, FollowUpRoute, InjectTestPause, NoticeBoard,
    NoticePublishHold, ParentInputWatch, RewindRecheckHold, RewindState, RewindTestHold,
    RouteCatalogOrigins, RouteSnapshot, SessionCommand, SessionEventReceiver, SessionEventSender,
    SessionHub, ShutdownTestHold, SubagentAcceptSendHold, SubagentTaintTestHold, SubscribeError,
    TurnOutcome,
};
use crate::subagents::ChildSessionConfig;

pub type ClientPromptReceipts = (
    oneshot::Receiver<Result<chat::PromptAccepted, chat::PromptInsertError>>,
    oneshot::Receiver<TurnOutcome>,
);

const SHUTDOWN_IDLE: u8 = 0;
const SHUTDOWN_STOPPING: u8 = 1;
const SHUTDOWN_STOPPED: u8 = 2;

struct ShutdownGate {
    phase: Arc<AtomicU8>,
    result: watch::Sender<Option<Result<(), String>>>,
    wait: watch::Receiver<Option<Result<(), String>>>,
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

// An unconfirmed owner must keep its residency charged even when its last
// Rust handle is dropped. Only confirmed actor + writer shutdown releases it.
struct ResidentHold(Option<protocol::ContentReservation>);
impl Drop for ResidentHold {
    fn drop(&mut self) {
        if let Some(lease) = self.0.take() {
            std::mem::forget(lease);
        }
    }
}

pub struct SessionHandle {
    residency: Mutex<ResidentHold>,
    stop_funding: OnceLock<crate::subagents::manager::StopFunding>,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    event_rx: Mutex<Option<SessionEventReceiver>>,
    session_id: String,
    cwd: PathBuf,
    session_path: PathBuf,
    #[allow(dead_code)]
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
    changes: Option<Arc<super::ChangesLedger>>,
    turn_gate: Arc<()>,
    budget: Option<Arc<protocol::ContentBudget>>,
    discovery_files: Option<Arc<dyn tools::FileBackend>>,
    workspace: Option<protocol::WorkspaceIdentity>,
    authorized_workspace: Option<protocol::WorkspaceIdentity>,
    /// Keeps a no-ledger subscription pending. A dropped sender would make
    /// `recv` ready forever and spin the session loop.
    changes_keepalive: Mutex<Vec<mpsc::UnboundedSender<tools::SessionChangesSnapshot>>>,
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
            residency: Mutex::new(ResidentHold(None)),
            stop_funding: OnceLock::new(),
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
            changes: None,
            changes_keepalive: Mutex::new(Vec::new()),
            turn_gate: Arc::new(()),
            budget: None,
            discovery_files: None,
            workspace: None,
            authorized_workspace: None,
        }
    }

    pub(crate) fn with_stop_funding(self, funding: crate::subagents::manager::StopFunding) -> Self {
        assert!(
            self.stop_funding.set(funding).is_ok(),
            "one original child diagnostic owner"
        );
        self
    }
    pub(crate) fn bind_stop_funding(
        &mut self,
        id: &str,
        budget: &Arc<protocol::ContentBudget>,
        sender: Option<&watch::Sender<crate::subagents::manager::StopReceipt>>,
    ) -> Result<(), protocol::BudgetExceeded> {
        if self.stop_funding.get().is_none() {
            let funding = crate::subagents::manager::StopFunding::prepare(id, Some(budget))?;
            let _ = self.stop_funding.set(funding);
        }
        self.stop_funding
            .get_mut()
            .expect("original child stop owner")
            .ensure_budget(budget, sender)
    }
    pub(crate) fn bind_native_stop_funding(&mut self, id: &str) {
        if self.stop_funding.get().is_none() {
            let funding = crate::subagents::manager::StopFunding::prepare(id, None)
                .unwrap_or_else(|_| unreachable!("native None has no content limit"));
            let _ = self.stop_funding.set(funding);
        }
    }
    pub(crate) fn stop_funding(&self) -> &crate::subagents::manager::StopFunding {
        self.stop_funding.get_or_init(|| {
            assert!(
                self.budget.is_none(),
                "connected child factory admits diagnostics before bootstrap"
            );
            crate::subagents::manager::StopFunding::prepare(&self.session_id, None)
                .unwrap_or_else(|_| unreachable!("native None has no content limit"))
        })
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

    pub(crate) fn with_discovery_files(mut self, files: Arc<dyn tools::FileBackend>) -> Self {
        self.discovery_files = Some(files);
        self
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

    pub fn changes_ledger(&self) -> Option<Arc<super::ChangesLedger>> {
        self.changes.clone()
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

    pub(crate) fn with_inject_pause(
        mut self,
        inject_pause: Arc<Mutex<Option<InjectTestPause>>>,
    ) -> Self {
        self.inject_pause = inject_pause;
        self
    }

    /// One-shot integration fixture barrier at the actual receipt producer.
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

    pub async fn shutdown_subagents_owned(&self) -> tools::OwnedSubagentResult<()> {
        match self.subagent_control() {
            Some(control) => control.shutdown_owned().await,
            None => Ok(()),
        }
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
    #[doc(hidden)]
    pub fn frozen_event_sender_for_test(&self) -> Option<SessionEventSender> {
        self.events.as_ref()?.frozen_test_sender()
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
        match self.bridge.as_ref() {
            Some(bridge) => bridge.tasks.running_snapshots(),
            None => Vec::new(),
        }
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

    pub async fn shutdown(&self) -> Result<(), String> {
        self.hub.cancel_immediate_turn();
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
                    .send(SessionCommand::ConfirmShutdown { respond_to: tx })
                    .is_err()
                {
                    let _ = self.shutdown_gate.result.send(Some(Ok(())));
                    self.shutdown_gate
                        .phase
                        .store(SHUTDOWN_STOPPED, Ordering::SeqCst);
                    return Ok(());
                }
                let result_tx = self.shutdown_gate.result.clone();
                let phase = Arc::clone(&self.shutdown_gate.phase);
                tokio::spawn(async move {
                    let result = rx.await.unwrap_or(Ok(()));
                    let _ = result_tx.send(Some(result));
                    phase.store(SHUTDOWN_STOPPED, Ordering::SeqCst);
                });
                let mut wait = self.shutdown_gate.wait.clone();
                let result = loop {
                    if let Some(result) = wait.borrow().clone() {
                        break result;
                    }
                    if wait.changed().await.is_err() {
                        break Ok(());
                    }
                };
                self.shutdown_gate
                    .phase
                    .store(SHUTDOWN_STOPPED, Ordering::SeqCst);
                result
            }
            Err(_) => self.await_shutdown_receipt().await,
        }
    }

    /// Callers that arrive while stopping, or after `STOPPED`, share the
    /// receipt the collector task stored. An empty watch is waited on; `Ok(())`
    /// is not invented for a value that is about to be published.
    async fn await_shutdown_receipt(&self) -> Result<(), String> {
        let mut wait = self.shutdown_gate.wait.clone();
        loop {
            if let Some(result) = wait.borrow().clone() {
                return result;
            }
            if wait.changed().await.is_err() {
                return wait.borrow().clone().unwrap_or(Ok(()));
            }
        }
    }

    pub async fn snapshot_for_subagent(&self) -> Result<ChildSessionConfig, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SnapshotForSubagent { respond_to: tx })
            .map_err(|_| "session actor closed".to_string())?;
        rx.await.map_err(|_| "session actor closed".to_string())?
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
        if matches!(
            &cmd,
            SessionCommand::Cancel { .. }
                | SessionCommand::Shutdown
                | SessionCommand::ConfirmShutdown { .. }
        ) {
            self.hub.cancel_immediate_turn();
        }
        let _ = self.cmd_tx.send(cmd);
    }

    pub(crate) fn cancel_immediate_turn(&self) {
        self.hub.cancel_immediate_turn();
    }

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

    pub async fn items(&self) -> Result<chat::HistorySnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::GetItems { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())?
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
    pub(crate) fn fork_handle(&self) -> Result<crate::fork::ForkHandle, String> {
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
        let children = self.fork_tree(transactions.content_budget()).await?;
        let owner = self.fork_handle()?;
        let _actor = owner.freeze_actor().await?;
        owner
            .chat
            .fork_with_children(transactions, target, children)
            .await
            .map_err(|e| e.to_string())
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
        let mut residency = self.residency.lock().expect("residency");
        // A second attachment refers to the same real actor, not a new slot.
        // Never replace and prematurely release its original owner lease.
        if residency.0.is_none() {
            residency.0 = Some(lease);
        }
    }
    pub async fn shutdown_history(&self) -> Result<(), String> {
        if let Some(chat) = &self.chat {
            chat.shutdown_history()
                .await
                .map_err(|error| error.to_string())?;
        }
        if self.shutdown_gate.phase.load(Ordering::SeqCst) == SHUTDOWN_STOPPED
            && self
                .shutdown_gate
                .wait
                .borrow()
                .as_ref()
                .is_some_and(Result::is_ok)
        {
            self.residency.lock().expect("residency").0.take();
        }
        Ok(())
    }

    pub(crate) async fn shutdown_history_owned(&self) -> tools::OwnedSubagentResult<()> {
        if let Some(chat) = &self.chat {
            let funding = self.stop_funding();
            let prepared = funding.source().map_err(tools::OwnedSubagentError::Quota)?;
            let fallback = funding.source().map_err(tools::OwnedSubagentError::Quota)?;
            let bytes = tools::diagnostic_oneshot_metadata_bytes::<
                Result<tools::PreparedDiagnostic, tools::Diagnostic>,
            >();
            if let Some(space) = funding.workspace() {
                let extra = space
                    .prepare_capacity(0, bytes)
                    .map_err(tools::OwnedSubagentError::Quota)?;
                space.supply(extra);
            }
            let (reply, receipt) = tools::diagnostic_channel(None, funding.workspace())
                .map_err(tools::OwnedSubagentError::Quota)?;
            chat.shutdown_history_owned(prepared, fallback, reply, receipt)
                .await
                .map_err(tools::OwnedSubagentError::Persistence)?;
        }
        if self.shutdown_gate.phase.load(Ordering::SeqCst) == SHUTDOWN_STOPPED
            && self
                .shutdown_gate
                .wait
                .borrow()
                .as_ref()
                .is_some_and(Result::is_ok)
        {
            self.residency.lock().expect("residency").0.take();
        }
        Ok(())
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
        rx.await.map_err(|_| "session actor closed".to_string())?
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
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub async fn replace_routes(
        &self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
    ) {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReplaceRoutes {
            routes,
            default_thinking_level,
            origins: None,
            respond_to: tx,
        });
        let _ = rx.await;
    }

    pub async fn replace_routes_with_provider_origins(
        &self,
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
        origins: RouteCatalogOrigins,
    ) {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReplaceRoutes {
            routes,
            default_thinking_level,
            origins: Some(origins),
            respond_to: tx,
        });
        let _ = rx.await;
    }

    pub async fn set_route(&self, route_name: String, model_id: String) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetRoute {
            route_name,
            model_id,
            respond_to: tx,
        });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub async fn set_effort(&self, level: ThinkingLevel) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::SetEffort {
            level,
            respond_to: tx,
        });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub fn set_auto_compact_threshold(&self, percent: u8) {
        self.send(SessionCommand::SetAutoCompactThreshold { percent });
    }

    pub async fn auto_compact_threshold_percent(&self) -> Result<u8, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::ReadAutoCompactThreshold { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())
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
