use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use protocol::{SubagentNoticeDraft, SubagentNoticeStatus};
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    FileOpLock, PermissionHandle, SubagentDelivery, SubagentError, SubagentInterruptResult,
    SubagentListResult, SubagentListRow, SubagentSnapshot, SubagentSpawnResult, SubagentStatus,
    SubagentUpdate, SubagentWaitResult,
};

use super::config::{ChildConfigResolver, ChildSessionConfig};
use super::factory::{ChildSessionFactory, SpawnPause, SpawnTestGate};
use super::store::{valid_agent_id, SubagentRecord, SubagentStore};
use crate::session::{
    AdmissionMirror, FollowUpRoute, NoticeAnnounceHold, NoticeBoard, NoticePublishHold,
    ParentInputWatch, SessionCommand, SessionEvent, SessionEventReceiver, SessionEventSender,
    SessionHandle, TurnOutcome,
};
use crate::HostError;

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_NOTICE_BYTES: usize = 8 * 1024;
const QUEUE_PREFIX: &str = "The parent agent queued a follow-up task:";
const CANCELLED_BODY: &str = "The turn was cancelled.";

/// Test gates for `wait`. `SpawnTestGate::pause_at` is ignored.
#[derive(Clone, Default)]
pub struct WaitTestHooks {
    pub timeout_fire: Option<Arc<Notify>>,
    pub before_claim: Option<SpawnTestGate>,
    pub after_subscribe_before_recheck: Option<SpawnTestGate>,
    /// After a miss and before parking on the futures registered above it.
    pub after_recheck_before_park: Option<SpawnTestGate>,
    /// `notify_one` when `wait` is about to park.
    pub parked: Option<Arc<Notify>>,
    pub on_timeout_before_recheck: Option<SpawnTestGate>,
}

const MAX_RESIDENT: usize = 4;
const MAX_LIST_ROWS: usize = 64;
const SUBAGENT_TAINT_REASON: &str =
    "subagent uses an independent checkpoint; parent rewind cannot cover all of its changes";

#[derive(Clone)]
pub struct SubagentParent {
    session_id: String,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    #[allow(dead_code)]
    permission: Arc<dyn PermissionHandle>,
    #[allow(dead_code)]
    file_lock: FileOpLock,
    #[allow(dead_code)]
    events: SessionEventSender,
    #[allow(dead_code)]
    parent_path: PathBuf,
    #[allow(dead_code)]
    config_resolver: Arc<dyn ChildConfigResolver>,
    subagents_enabled: bool,
    notices: Arc<NoticeBoard>,
    parent_input: Arc<ParentInputWatch>,
    notice_hold: Arc<Mutex<Option<NoticePublishHold>>>,
    announce_hold: Arc<Mutex<Option<NoticeAnnounceHold>>>,
}

impl SubagentParent {
    pub fn from_session(
        handle: &SessionHandle,
        config_resolver: Arc<dyn ChildConfigResolver>,
    ) -> Result<Self, SubagentError> {
        let file_lock = handle
            .file_op_lock()
            .ok_or_else(|| SubagentError::Runtime("session file lock unavailable".into()))?;
        let events = handle
            .event_sender()
            .ok_or_else(|| SubagentError::Runtime("session events unavailable".into()))?;
        Ok(Self {
            session_id: handle.session_id(),
            cmd_tx: handle.command_sender(),
            permission: handle.permission(),
            file_lock,
            events,
            parent_path: handle.session_path(),
            config_resolver,
            subagents_enabled: handle.subagents_enabled(),
            notices: handle.notice_board(),
            parent_input: handle.parent_input(),
            notice_hold: Arc::clone(&handle.hub().notice_hold),
            announce_hold: Arc::clone(&handle.hub().announce_hold),
        })
    }

    fn set_notice_publish_hold(&self, hold: Option<NoticePublishHold>) {
        *self
            .notice_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hold;
    }

    fn set_notice_announce_hold(&self, hold: Option<NoticeAnnounceHold>) {
        *self
            .announce_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hold;
    }

    async fn snapshot(&self) -> Result<ChildSessionConfig, SubagentError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SnapshotForSubagent { respond_to: tx })
            .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        match rx.await {
            Ok(Ok(config)) => Ok(config),
            Ok(Err(message)) => Err(SubagentError::Runtime(message)),
            Err(_) => Err(SubagentError::Runtime("session actor closed".into())),
        }
    }

    fn begin_mark(&self) -> Result<oneshot::Receiver<Result<u64, String>>, SubagentError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: SUBAGENT_TAINT_REASON.to_string(),
                rollback: false,
                preserve: None,
                respond_to: tx,
            })
            .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        Ok(rx)
    }

    async fn rollback_mark(&self, preserve: Option<u64>) -> Result<(), SubagentError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: SUBAGENT_TAINT_REASON.to_string(),
                rollback: true,
                preserve,
                respond_to: tx,
            })
            .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        match rx.await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(message)) => Err(SubagentError::Runtime(message)),
            Err(_) => Err(SubagentError::Runtime("session actor closed".into())),
        }
    }
}

/// Pins for one open checkpoint. A new id from `begin_prompt` starts at zero;
/// sticky pins from the previous checkpoint do not block its rollback.
#[derive(Default)]
struct TaintLedger {
    checkpoint_id: Option<u64>,
    kept: usize,
    pending: usize,
}

enum PinRollback {
    No,
    Clear { preserve: Option<u64> },
}

impl TaintLedger {
    fn charge_pending(&mut self) {
        self.pending += 1;
    }

    fn keep(&mut self, id: u64) {
        self.pending = self.pending.saturating_sub(1);
        if self.checkpoint_id != Some(id) {
            self.checkpoint_id = Some(id);
            self.kept = 0;
        }
        self.kept += 1;
    }

    fn discard_pending(&mut self, landed: Option<u64>) -> PinRollback {
        self.pending = self.pending.saturating_sub(1);
        if let Some(id) = landed {
            if self.checkpoint_id != Some(id) {
                return PinRollback::Clear {
                    preserve: self.checkpoint_id,
                };
            }
        }
        if self.pending > 0 || self.kept > 0 {
            if landed.is_none() && self.kept > 0 {
                return PinRollback::Clear {
                    preserve: self.checkpoint_id,
                };
            }
            return PinRollback::No;
        }
        PinRollback::Clear { preserve: None }
    }

    fn release_kept(&mut self, id: u64) -> PinRollback {
        if self.checkpoint_id != Some(id) {
            return PinRollback::No;
        }
        self.kept = self.kept.saturating_sub(1);
        if self.kept == 0 && self.pending == 0 {
            PinRollback::Clear { preserve: None }
        } else {
            PinRollback::No
        }
    }
}

pub struct SubagentBoot {
    store: SubagentStore,
    records: Vec<SubagentRecord>,
}

impl SubagentBoot {
    pub fn empty(store: SubagentStore) -> Self {
        Self {
            store,
            records: Vec::new(),
        }
    }
}

struct CommitGate {
    ready: AtomicBool,
    notify: Notify,
}

impl CommitGate {
    fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn open(&self) {
        self.ready.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

struct ChildView {
    admission: Arc<AdmissionMirror>,
    live_status: Mutex<Option<SubagentStatus>>,
    live_submission: Mutex<Option<String>>,
    terminal_seq: AtomicU64,
    status_notify: Notify,
}

impl ChildView {
    fn new(admission: Arc<AdmissionMirror>) -> Self {
        Self {
            admission,
            live_status: Mutex::new(None),
            live_submission: Mutex::new(None),
            terminal_seq: AtomicU64::new(0),
            status_notify: Notify::new(),
        }
    }

    fn set_live(&self, status: SubagentStatus, submission_id: Option<String>) {
        if let Some(submission_id) = submission_id {
            *self
                .live_submission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(submission_id);
        }
        *self
            .live_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(status);
    }
}

struct Resident {
    handle: SessionHandle,
    #[allow(dead_code)]
    events: JoinHandle<()>,
    cmd: tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    view: Arc<ChildView>,
    last_accepted: Arc<Mutex<Option<String>>>,
}

struct ManagerState {
    generation: u64,
    reserved: usize,
    resident: usize,
    taint: TaintLedger,
    records: BTreeMap<String, SubagentRecord>,
    runtimes: BTreeMap<String, Resident>,
}

struct Shared {
    state: Arc<Mutex<ManagerState>>,
    parent: SubagentParent,
    factory: ChildSessionFactory,
    store: SubagentStore,
    gate: Mutex<Option<SpawnTestGate>>,
    live: Arc<AtomicUsize>,
    lifetime: CancellationToken,
    taint_lock: tokio::sync::Mutex<()>,
    wait_hooks: Mutex<Option<WaitTestHooks>>,
}

struct ManagerLifetime {
    token: CancellationToken,
}

impl Drop for ManagerLifetime {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

struct LiveGuard(Arc<AtomicUsize>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct SlotGuard {
    state: Arc<Mutex<ManagerState>>,
    armed: AtomicBool,
}

impl SlotGuard {
    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.reserved = state.reserved.saturating_sub(1);
        }
    }
}

struct CallAbort(CancellationToken);

impl Drop for CallAbort {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Clone)]
pub struct SubagentManager {
    shared: Arc<Shared>,
    _lifetime: Arc<ManagerLifetime>,
}

impl SubagentManager {
    pub fn new(parent: SubagentParent, factory: ChildSessionFactory, boot: SubagentBoot) -> Self {
        let mut records = BTreeMap::new();
        for record in boot.records {
            records.insert(record.snapshot.agent_id.clone(), record);
        }
        let lifetime = CancellationToken::new();
        let shared = Arc::new(Shared {
            state: Arc::new(Mutex::new(ManagerState {
                generation: 1,
                reserved: 0,
                resident: 0,
                taint: TaintLedger::default(),
                records,
                runtimes: BTreeMap::new(),
            })),
            parent,
            factory,
            store: boot.store,
            gate: Mutex::new(None),
            live: Arc::new(AtomicUsize::new(0)),
            lifetime: lifetime.clone(),
            taint_lock: tokio::sync::Mutex::new(()),
            wait_hooks: Mutex::new(None),
        });
        Self {
            shared,
            _lifetime: Arc::new(ManagerLifetime { token: lifetime }),
        }
    }

    pub fn set_spawn_test_gate(&self, gate: Option<SpawnTestGate>) {
        self.shared.factory.set_return_gate(gate.clone());
        *self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = gate;
    }

    pub fn has_open_agents(&self) -> bool {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.reserved.saturating_add(state.resident) > 0
    }

    pub fn live_supervisors(&self) -> usize {
        self.shared.live.load(Ordering::SeqCst)
    }

    pub fn lookup(&self, id: &str) -> Result<SubagentSnapshot, SubagentError> {
        if !valid_agent_id(id) {
            return Err(SubagentError::NotFound);
        }
        let _visible = self.shared.parent.notices.lock_visible();
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = state.records.get(id) else {
            return Err(SubagentError::NotFound);
        };
        let mut snap = record.snapshot.clone();
        if let Some(resident) = state.runtimes.get(id) {
            if let Some(status) = *resident
                .view
                .live_status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
            {
                snap.status = status;
            }
            if let Some(submission) = resident
                .view
                .live_submission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            {
                snap.submission_id = Some(submission);
            }
        }
        Ok(snap)
    }

    pub async fn list(&self) -> Result<SubagentListResult, SubagentError> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut agents: Vec<SubagentListRow> = state
            .records
            .values()
            .map(|record| SubagentListRow {
                agent_id: record.snapshot.agent_id.clone(),
                status: record.snapshot.status,
                resident: record.resident,
                reloadable: record.reloadable,
                submission_id: record.snapshot.submission_id.clone(),
            })
            .collect();
        agents.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        let truncated = agents.len() > MAX_LIST_ROWS;
        agents.truncate(MAX_LIST_ROWS);
        Ok(SubagentListResult { agents, truncated })
    }

    pub async fn snapshots(&self) -> Result<Vec<SubagentSnapshot>, SubagentError> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut snaps: Vec<SubagentSnapshot> = state
            .records
            .values()
            .map(|record| record.snapshot.clone())
            .collect();
        snaps.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        snaps.truncate(MAX_LIST_ROWS);
        Ok(snaps)
    }

    pub async fn spawn(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        if !self.shared.parent.subagents_enabled {
            return Err(SubagentError::Runtime("subagents cannot spawn".into()));
        }
        let call = CancellationToken::new();
        let abort = CallAbort(call.clone());
        let (tx, rx) = oneshot::channel();
        self.shared.live.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        let caller = cancel.clone();
        let call_for_task = call.clone();
        tokio::spawn(async move {
            let _live = LiveGuard(Arc::clone(&shared.live));
            let result = run_spawn(shared, caller, call_for_task, message).await;
            let _ = tx.send(result);
        });
        let result = match rx.await {
            Ok(result) => result,
            Err(_) => Err(SubagentError::Cancelled),
        };
        drop(abort);
        result
    }

    pub fn set_wait_test_hooks(&self, hooks: Option<WaitTestHooks>) {
        *self
            .shared
            .wait_hooks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hooks;
    }

    pub fn set_notice_publish_hold(&self, hold: Option<NoticePublishHold>) {
        self.shared.parent.set_notice_publish_hold(hold);
    }

    pub fn set_notice_announce_hold(&self, hold: Option<NoticeAnnounceHold>) {
        self.shared.parent.set_notice_announce_hold(hold);
    }

    pub fn set_resident_accept_send_hold(
        &self,
        agent_id: &str,
        hold: Option<crate::session::SubagentAcceptSendHold>,
    ) {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(resident) = state.runtimes.get(agent_id) {
            resident.handle.set_subagent_accept_send_hold(hold);
        }
    }

    pub async fn send_message(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> Result<String, SubagentError> {
        if self.shared.lifetime.is_cancelled() {
            return Err(SubagentError::ShuttingDown);
        }
        if message.trim().is_empty() {
            return Err(SubagentError::InvalidArguments(
                "Message must not be blank.".into(),
            ));
        }
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(SubagentError::InvalidArguments(
                "Message exceeds 64 KiB.".into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(SubagentError::Cancelled);
        }
        let record = self.lookup(id)?;
        if !record.resident {
            return Err(SubagentError::NotResumable);
        }
        let (cmd, admission, last_accepted) = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let resident = state.runtimes.get(id).ok_or(SubagentError::NotResumable)?;
            (
                resident.cmd.clone(),
                Arc::clone(&resident.view.admission),
                Arc::clone(&resident.last_accepted),
            )
        };
        let written = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.generation = state.generation.saturating_add(1);
            state.generation
        };
        let mark = self.pin_followup(cancel).await;
        let (kept_id, charged, checkpoint) = match mark {
            Ok(id) => (Some(id), true, id),
            Err(err) => {
                rollback_generation(&self.shared, written);
                return Err(err);
            }
        };
        let _ = checkpoint;
        let running_key = admission.running_key();
        let route = match delivery {
            SubagentDelivery::Steer => match running_key {
                Some(expected_target) => FollowUpRoute::SteerCurrent { expected_target },
                None => FollowUpRoute::Queue,
            },
            SubagentDelivery::Queue => FollowUpRoute::Queue,
        };
        let text = match delivery {
            SubagentDelivery::Queue => format!("{QUEUE_PREFIX}\n\n{message}"),
            SubagentDelivery::Steer => message,
        };
        let prompt_id = uuid::Uuid::now_v7().to_string();
        let (accept_tx, mut accept_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        if cmd
            .send(SessionCommand::SubmitSubagentPrompt {
                prompt_id,
                text,
                image_spans: Vec::new(),
                route,
                accept: accept_tx,
                respond_to: done_tx,
            })
            .is_err()
        {
            rollback_generation(&self.shared, written);
            self.release_followup_pin(kept_id, charged).await;
            drop(done_rx);
            return Err(SubagentError::Runtime("session actor closed".into()));
        }
        if let Err(err) = self
            .pause_gate(SpawnPause::BeforeAcceptObserve, cancel)
            .await
        {
            let observed = note_followup_cancelled(&mut accept_rx, &self.shared).await;
            if !observed {
                rollback_generation(&self.shared, written);
                self.release_followup_pin(kept_id, charged).await;
            }
            drop(done_rx);
            return Err(err);
        }
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::ShuttingDown),
            value = &mut accept_rx => Ok(value),
        };
        let accepted = match outcome {
            Ok(Ok(Ok(()))) => true,
            Ok(Ok(Err(message))) => {
                rollback_generation(&self.shared, written);
                self.release_followup_pin(kept_id, charged).await;
                drop(done_rx);
                return Err(SubagentError::Runtime(message));
            }
            Ok(Err(_)) => {
                rollback_generation(&self.shared, written);
                self.release_followup_pin(kept_id, charged).await;
                drop(done_rx);
                return Err(SubagentError::Runtime("session actor closed".into()));
            }
            Err(err) => {
                let observed = note_followup_cancelled(&mut accept_rx, &self.shared).await;
                if !observed {
                    rollback_generation(&self.shared, written);
                    self.release_followup_pin(kept_id, charged).await;
                }
                drop(done_rx);
                return Err(err);
            }
        };
        if !accepted {
            drop(done_rx);
            return Err(SubagentError::Cancelled);
        }
        let submission = last_accepted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| SubagentError::Runtime("accepted submission missing".into()))?;
        drop(done_rx);
        Ok(submission)
    }

    pub async fn wait(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<SubagentWaitResult, SubagentError> {
        if self.shared.lifetime.is_cancelled() {
            return Err(SubagentError::ShuttingDown);
        }
        let hooks = self
            .shared
            .wait_hooks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let hooks = hooks.unwrap_or_default();
        if let Some(gate) = hooks.before_claim.clone() {
            park_wait_gate(&gate, cancel, &self.shared.lifetime).await?;
        }
        let board = Arc::clone(&self.shared.parent.notices);
        let parent_input = Arc::clone(&self.shared.parent.parent_input);
        if let Some(result) = self.claim_ready(&board, timeout_ms, &parent_input) {
            return Ok(result);
        }
        let mut saw_subscribe_gate = false;
        let mut saw_recheck_gap = false;
        loop {
            let notice_notified = board.notify().notified();
            let parent_notified = parent_input.notify().notified();
            tokio::pin!(notice_notified);
            tokio::pin!(parent_notified);
            // `notify_waiters` keeps no permit. Register both futures before
            // the recheck, then park on this same pair.
            let _ = notice_notified.as_mut().enable();
            let _ = parent_notified.as_mut().enable();
            if !saw_subscribe_gate {
                if let Some(gate) = hooks.after_subscribe_before_recheck.clone() {
                    saw_subscribe_gate = true;
                    park_wait_gate(&gate, cancel, &self.shared.lifetime).await?;
                }
            }
            if let Some(result) = self.claim_ready(&board, timeout_ms, &parent_input) {
                return Ok(result);
            }
            if !saw_recheck_gap {
                if let Some(gate) = hooks.after_recheck_before_park.clone() {
                    saw_recheck_gap = true;
                    park_wait_gate(&gate, cancel, &self.shared.lifetime).await?;
                }
            }
            if let Some(parked) = hooks.parked.clone() {
                parked.notify_one();
            }
            let timeout_fire = hooks.timeout_fire.clone();
            let sleep_ms = timeout_ms;
            let cancelled = tokio::select! {
                biased;
                _ = cancel.cancelled() => true,
                _ = self.shared.lifetime.cancelled() => {
                    return Err(SubagentError::ShuttingDown);
                }
                _ = &mut notice_notified => false,
                _ = &mut parent_notified => false,
                _ = async {
                    if let Some(fire) = timeout_fire {
                        fire.notified().await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    }
                } => {
                    if let Some(gate) = hooks.on_timeout_before_recheck.clone() {
                        park_wait_gate(&gate, cancel, &self.shared.lifetime).await?;
                    }
                    if let Some(result) = self.claim_if_any(&board) {
                        return Ok(result);
                    }
                    if parent_input.is_pending() {
                        return Ok(SubagentWaitResult {
                            updated: Vec::new(),
                            timed_out: false,
                            interrupted: true,
                            truncated: false,
                        });
                    }
                    return Ok(SubagentWaitResult {
                        updated: Vec::new(),
                        timed_out: true,
                        interrupted: false,
                        truncated: false,
                    });
                }
            };
            if cancelled {
                return Err(SubagentError::Cancelled);
            }
        }
    }

    pub async fn interrupt(&self, id: &str) -> Result<SubagentInterruptResult, SubagentError> {
        let record = self.lookup(id)?;
        let previous = record.status;
        if !record.resident {
            return Ok(SubagentInterruptResult {
                agent_id: id.to_string(),
                previous_status: previous,
                status: previous,
            });
        }
        let (cmd, view) = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(resident) = state.runtimes.get(id) else {
                return Ok(SubagentInterruptResult {
                    agent_id: id.to_string(),
                    previous_status: previous,
                    status: previous,
                });
            };
            (resident.cmd.clone(), Arc::clone(&resident.view))
        };
        if previous != SubagentStatus::Running {
            return Ok(SubagentInterruptResult {
                agent_id: id.to_string(),
                previous_status: previous,
                status: previous,
            });
        }
        let before_seq = view.terminal_seq.load(Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        cmd.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: tx,
        })
        .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        let _ = rx.await;
        loop {
            let notified = view.status_notify.notified();
            tokio::pin!(notified);
            let seq = view.terminal_seq.load(Ordering::SeqCst);
            let status = self.lookup(id).map(|snap| snap.status).unwrap_or(previous);
            if seq != before_seq || status != SubagentStatus::Running {
                return Ok(SubagentInterruptResult {
                    agent_id: id.to_string(),
                    previous_status: previous,
                    status,
                });
            }
            notified.await;
        }
    }

    fn claim_ready(
        &self,
        board: &NoticeBoard,
        timeout_ms: u64,
        parent_input: &ParentInputWatch,
    ) -> Option<SubagentWaitResult> {
        let (updated, truncated) = self.take_notices(board);
        if !updated.is_empty() {
            return Some(SubagentWaitResult {
                updated,
                timed_out: false,
                interrupted: false,
                truncated,
            });
        }
        if timeout_ms == 0 {
            return Some(SubagentWaitResult {
                updated,
                timed_out: false,
                interrupted: false,
                truncated,
            });
        }
        if parent_input.is_pending() {
            return Some(SubagentWaitResult {
                updated: Vec::new(),
                timed_out: false,
                interrupted: true,
                truncated: false,
            });
        }
        None
    }

    fn claim_if_any(&self, board: &NoticeBoard) -> Option<SubagentWaitResult> {
        let (updated, truncated) = self.take_notices(board);
        if updated.is_empty() {
            return None;
        }
        Some(SubagentWaitResult {
            updated,
            timed_out: false,
            interrupted: false,
            truncated,
        })
    }

    fn take_notices(&self, board: &NoticeBoard) -> (Vec<SubagentUpdate>, bool) {
        let (wakes, truncated) = board.claim();
        let updated = wakes
            .into_iter()
            .map(|wake| SubagentUpdate {
                status: self
                    .lookup(&wake.agent_id)
                    .map(|snap| snap.status)
                    .unwrap_or(SubagentStatus::Completed),
                agent_id: wake.agent_id,
            })
            .collect();
        (updated, truncated)
    }

    async fn pin_followup(&self, cancel: &CancellationToken) -> Result<u64, SubagentError> {
        let shared = Arc::clone(&self.shared);
        let _lock = shared.taint_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(SubagentError::Cancelled);
        }
        if shared.lifetime.is_cancelled() {
            return Err(SubagentError::ShuttingDown);
        }
        {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.taint.charge_pending();
        }
        let rx = match shared.parent.begin_mark() {
            Ok(rx) => rx,
            Err(err) => {
                let action = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .taint
                    .discard_pending(None);
                drop(_lock);
                if let PinRollback::Clear { preserve } = action {
                    let _ = shared.parent.rollback_mark(preserve).await;
                }
                return Err(err);
            }
        };
        let mut rx = rx;
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
            _ = shared.lifetime.cancelled() => Err(SubagentError::ShuttingDown),
            value = &mut rx => Ok(value),
        };
        match outcome {
            Ok(Ok(Ok(id))) => {
                shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .taint
                    .keep(id);
                Ok(id)
            }
            Ok(Ok(Err(message))) => {
                let action = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .taint
                    .discard_pending(None);
                drop(_lock);
                if let PinRollback::Clear { preserve } = action {
                    let _ = shared.parent.rollback_mark(preserve).await;
                }
                Err(SubagentError::Runtime(message))
            }
            Ok(Err(_)) => {
                let action = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .taint
                    .discard_pending(None);
                drop(_lock);
                if let PinRollback::Clear { preserve } = action {
                    let _ = shared.parent.rollback_mark(preserve).await;
                }
                Err(SubagentError::Runtime("session actor closed".into()))
            }
            Err(err) => {
                let landed = match rx.try_recv() {
                    Ok(Ok(id)) => Some(id),
                    _ => None,
                };
                let action = shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .taint
                    .discard_pending(landed);
                drop(_lock);
                if let PinRollback::Clear { preserve } = action {
                    let _ = shared.parent.rollback_mark(preserve).await;
                }
                Err(err)
            }
        }
    }

    async fn release_followup_pin(&self, kept_id: Option<u64>, charged: bool) {
        if !charged && kept_id.is_none() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let _lock = shared.taint_lock.lock().await;
        let action = {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match kept_id {
                Some(id) => state.taint.release_kept(id),
                None => state.taint.discard_pending(None),
            }
        };
        if let PinRollback::Clear { preserve } = action {
            let _ = shared.parent.rollback_mark(preserve).await;
        }
    }

    async fn pause_gate(
        &self,
        phase: SpawnPause,
        cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let gate = self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(gate) = gate else {
            return Ok(());
        };
        if gate.pause_at != phase {
            return Ok(());
        }
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_waiters();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::ShuttingDown),
            _ = gate.release.notified() => Ok(()),
        }
    }
}

fn try_reserve(shared: &Shared) -> Result<(SlotGuard, u64), SubagentError> {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.reserved.saturating_add(state.resident) >= MAX_RESIDENT {
        return Err(SubagentError::CapacityExceeded);
    }
    state.reserved += 1;
    let generation = state.generation;
    drop(state);
    Ok((
        SlotGuard {
            state: Arc::clone(&shared.state),
            armed: AtomicBool::new(true),
        },
        generation,
    ))
}

struct Attempt {
    shared: Arc<Shared>,
    guard: Option<SlotGuard>,
    agent_id: Option<String>,
    handle: Option<SessionHandle>,
    slot: Option<Arc<Mutex<Option<SessionHandle>>>>,
    drain: Option<JoinHandle<()>>,
    commit_gate: Option<Arc<CommitGate>>,
    child_view: Option<Arc<ChildView>>,
    child_cmd: Option<tokio::sync::mpsc::UnboundedSender<SessionCommand>>,
    last_accepted: Option<Arc<Mutex<Option<String>>>>,
    pinned: bool,
    checkpoint_id: Option<u64>,
    accepted: bool,
}

async fn run_spawn(
    shared: Arc<Shared>,
    caller: CancellationToken,
    call: CancellationToken,
    message: String,
) -> Result<SubagentSpawnResult, SubagentError> {
    let (guard, generation) = try_reserve(&shared)?;
    let mut attempt = Attempt {
        shared: Arc::clone(&shared),
        guard: Some(guard),
        agent_id: None,
        handle: None,
        slot: None,
        drain: None,
        commit_gate: None,
        child_view: None,
        child_cmd: None,
        last_accepted: None,
        pinned: false,
        checkpoint_id: None,
        accepted: false,
    };
    let result = attempt.execute(&caller, &call, message, generation).await;
    if result.is_err() {
        let rollback = matches!(result, Err(SubagentError::Cancelled));
        attempt.cleanup(rollback).await;
    }
    result
}

impl Attempt {
    async fn execute(
        &mut self,
        caller: &CancellationToken,
        call: &CancellationToken,
        message: String,
        generation: u64,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        let config = until_stop(
            call,
            caller,
            &self.shared.lifetime,
            self.shared.parent.snapshot(),
        )
        .await??;
        self.remember_pending(&config)?;
        self.pause(SpawnPause::BeforeTaint, call, caller).await?;
        self.mark(call, caller).await?;
        self.create_child(config, call, caller).await?;
        self.pause(SpawnPause::AfterActorCreated, call, caller)
            .await?;
        self.subscribe()?;
        self.pause(SpawnPause::BeforeInitialSubmit, call, caller)
            .await?;
        self.accept_initial(message, call, caller).await?;
        self.pause(SpawnPause::AfterAcceptBeforeCommit, call, caller)
            .await?;
        self.commit(generation)
    }

    fn remember_pending(&mut self, config: &ChildSessionConfig) -> Result<(), SubagentError> {
        let id = uuid::Uuid::now_v7().to_string();
        let now = utc_now();
        let record = SubagentRecord {
            version: 1,
            parent_session_id: self.shared.parent.session_id.clone(),
            depth: 1,
            created_at: now.clone(),
            updated_at: now,
            resident: false,
            reloadable: false,
            creation_config: config.reload_spec.clone(),
            reload_failure: None,
            snapshot: SubagentSnapshot {
                agent_id: id.clone(),
                submission_id: None,
                status: SubagentStatus::Pending,
                resident: false,
                reloadable: false,
                message: None,
                result_truncated: false,
                session_path: None,
                reload_failure: None,
            },
        };
        self.shared.store.write_record(&record)?;
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .records
            .insert(id.clone(), record);
        self.agent_id = Some(id);
        Ok(())
    }

    async fn pause(
        &self,
        phase: SpawnPause,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let gate = self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(gate) = gate else {
            return Ok(());
        };
        if gate.pause_at != phase {
            return Ok(());
        }
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        until_stop(call, caller, &self.shared.lifetime, gate.release.notified()).await?;
        Ok(())
    }

    async fn mark(
        &mut self,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let shared = Arc::clone(&self.shared);
        let _lock = shared.taint_lock.lock().await;
        if stopped(call, caller, &shared.lifetime) {
            return Err(SubagentError::Cancelled);
        }
        self.lock_state().taint.charge_pending();
        self.pinned = true;
        // Pin before the command is queued. Cancel wins a biased select over a
        // receipt already sitting in the oneshot, so failure still rolls back.
        let rx = match shared.parent.begin_mark() {
            Ok(rx) => rx,
            Err(err) => {
                self.abandon_unobserved(None).await;
                return Err(err);
            }
        };
        if let Err(err) = self.pause(SpawnPause::AfterTaintQueued, call, caller).await {
            self.abandon_unobserved_rx(rx).await;
            return Err(err);
        }
        let mut rx = rx;
        let outcome = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            value = &mut rx => Ok(value),
        };
        match outcome {
            Ok(Ok(Ok(id))) => {
                self.lock_state().taint.keep(id);
                self.checkpoint_id = Some(id);
                Ok(())
            }
            Ok(Ok(Err(message))) => {
                drop(rx);
                self.abandon_unobserved(None).await;
                Err(SubagentError::Runtime(message))
            }
            Ok(Err(_)) => {
                drop(rx);
                self.abandon_unobserved(None).await;
                Err(SubagentError::Runtime("session actor closed".into()))
            }
            Err(err) => {
                let landed = match rx.try_recv() {
                    Ok(Ok(id)) => Some(id),
                    Ok(Err(message)) => {
                        drop(rx);
                        self.abandon_unobserved(None).await;
                        return Err(SubagentError::Runtime(message));
                    }
                    Err(_) => None,
                };
                drop(rx);
                self.abandon_unobserved(landed).await;
                Err(err)
            }
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ManagerState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn abandon_unobserved_rx(&mut self, mut rx: oneshot::Receiver<Result<u64, String>>) {
        let landed = match rx.try_recv() {
            Ok(Ok(id)) => Some(id),
            _ => None,
        };
        drop(rx);
        self.abandon_unobserved(landed).await;
    }

    /// Drops the in-flight pin. Rollback is sent only after the mark command.
    async fn abandon_unobserved(&mut self, landed: Option<u64>) {
        let action = self.lock_state().taint.discard_pending(landed);
        self.pinned = false;
        self.checkpoint_id = None;
        if let PinRollback::Clear { preserve } = action {
            let _ = self.shared.parent.rollback_mark(preserve).await;
        }
    }

    async fn create_child(
        &mut self,
        config: ChildSessionConfig,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let slot = Arc::new(Mutex::new(None));
        self.slot = Some(Arc::clone(&slot));
        let factory = self.shared.factory.clone();
        let create = factory.create_tracked(config, Arc::clone(&slot));
        tokio::pin!(create);
        let created = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            result = &mut create => result.map_err(host_err),
        };
        drop(create);
        let leftover = self.slot.as_ref().and_then(|slot| {
            slot.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
        });
        if let Err(err) = created {
            if let Some(handle) = leftover {
                let _ = handle.shutdown().await;
            }
            return Err(err);
        }
        let Some(handle) = leftover else {
            return Err(SubagentError::Runtime(
                "child session handle missing".into(),
            ));
        };
        let path = handle.session_path().to_string_lossy().into_owned();
        self.handle = Some(handle);
        self.update_record(|record| {
            record.snapshot.session_path = Some(path);
            record.updated_at = utc_now();
        })?;
        Ok(())
    }

    fn subscribe(&mut self) -> Result<(), SubagentError> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        let events = handle
            .subscribe()
            .map_err(|_| SubagentError::Runtime("child events unavailable".into()))?;
        let gate = Arc::new(CommitGate::new());
        let view = Arc::new(ChildView::new(Arc::clone(&handle.hub().admission)));
        let agent_id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        let hook_view = Arc::clone(&view);
        let hook_shared = Arc::clone(&self.shared);
        let hook_agent = agent_id.clone();
        *handle
            .hub()
            .prompt_started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(move |prompt_id| {
            hook_view.set_live(SubagentStatus::Running, Some(prompt_id.to_string()));
            hook_view.status_notify.notify_waiters();
            if resident_record(&hook_shared, &hook_agent) {
                write_child_status(
                    &hook_shared,
                    &hook_agent,
                    SubagentStatus::Running,
                    Some(prompt_id.to_string()),
                );
            }
        }));
        let shared = Arc::clone(&self.shared);
        let gate_for_task = Arc::clone(&gate);
        let view_for_task = Arc::clone(&view);
        self.commit_gate = Some(gate);
        self.child_view = Some(view);
        self.child_cmd = Some(handle.command_sender());
        self.last_accepted = Some(handle.last_accepted_slot());
        self.drain = Some(tokio::spawn(async move {
            supervise_child(shared, agent_id, events, gate_for_task, view_for_task).await;
        }));
        Ok(())
    }

    async fn accept_initial(
        &mut self,
        message: String,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        let submitted = handle
            .submit_prompt(message)
            .map_err(SubagentError::Runtime)?;
        let prompt_id = submitted.prompt_id.clone();
        self.update_record(|record| {
            record.snapshot.submission_id = Some(prompt_id);
            record.updated_at = utc_now();
        })?;
        let mut accepted = submitted.accepted;
        if let Err(err) = self
            .pause(SpawnPause::BeforeAcceptObserve, call, caller)
            .await
        {
            return self.note_cancelled_accept(accepted, err).await;
        }
        let outcome = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            value = &mut accepted => Ok(value),
        };
        match outcome {
            Ok(Ok(Ok(()))) => {
                self.accepted = true;
                Ok(())
            }
            Ok(Ok(Err(message))) => Err(SubagentError::Runtime(message)),
            Ok(Err(_)) => Err(SubagentError::Runtime("session actor closed".into())),
            Err(err) => self.note_cancelled_accept(accepted, err).await,
        }
    }

    /// The child sending `Ok(())` is the linearization point, even if cancel won the select.
    /// `close` leaves a value sent before it visible to `try_recv` and rejects a later send.
    async fn note_cancelled_accept(
        &mut self,
        mut accepted: oneshot::Receiver<Result<(), String>>,
        err: SubagentError,
    ) -> Result<(), SubagentError> {
        self.park_spawn_gate(SpawnPause::CancelledAcceptBeforeClose)
            .await;
        accepted.close();
        match accepted.try_recv() {
            Ok(Ok(())) => {
                self.accepted = true;
                Err(SubagentError::Cancelled)
            }
            Ok(Err(message)) => Err(SubagentError::Runtime(message)),
            Err(_) => Err(err),
        }
    }

    /// Waits even though cancel has already won. `until_stop` would return immediately.
    async fn park_spawn_gate(&self, phase: SpawnPause) {
        let gate = self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(gate) = gate else {
            return;
        };
        if gate.pause_at != phase {
            return;
        }
        let release = gate.release.notified();
        tokio::pin!(release);
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        release.await;
    }

    fn commit(&mut self, generation: u64) -> Result<SubagentSpawnResult, SubagentError> {
        let id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        let running = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation {
                return Err(SubagentError::Cancelled);
            }
            let mut record = state
                .records
                .get(&id)
                .cloned()
                .ok_or(SubagentError::Cancelled)?;
            record.resident = true;
            record.reloadable = true;
            record.updated_at = utc_now();
            record.snapshot.status = SubagentStatus::Running;
            record.snapshot.resident = true;
            record.snapshot.reloadable = true;
            record
        };
        self.shared.store.write_record(&running)?;
        let handle = self
            .handle
            .take()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        let events = self
            .drain
            .take()
            .ok_or_else(|| SubagentError::Runtime("child events unavailable".into()))?;
        let cmd = self
            .child_cmd
            .take()
            .ok_or_else(|| SubagentError::Runtime("child command channel missing".into()))?;
        let view = self
            .child_view
            .take()
            .ok_or_else(|| SubagentError::Runtime("child runtime view missing".into()))?;
        let last_accepted = self
            .last_accepted
            .take()
            .ok_or_else(|| SubagentError::Runtime("child submission slot missing".into()))?;
        let commit_gate = self.commit_gate.take();
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation {
                self.handle = Some(handle);
                self.drain = Some(events);
                self.child_cmd = Some(cmd);
                self.child_view = Some(view);
                self.last_accepted = Some(last_accepted);
                self.commit_gate = commit_gate;
                return Err(SubagentError::Cancelled);
            }
            state.reserved = state.reserved.saturating_sub(1);
            state.resident += 1;
            if let Some(guard) = self.guard.as_ref() {
                guard.disarm();
            }
            state.records.insert(id.clone(), running.clone());
            state.runtimes.insert(
                id.clone(),
                Resident {
                    handle,
                    events,
                    cmd,
                    view,
                    last_accepted,
                },
            );
        }
        if let Some(gate) = commit_gate {
            gate.open();
        }
        Ok(SubagentSpawnResult {
            agent_id: id,
            submission_id: running.snapshot.submission_id.clone().unwrap_or_default(),
            status: SubagentStatus::Running,
            resident: true,
            reloadable: true,
        })
    }

    fn update_record(&self, mutate: impl FnOnce(&mut SubagentRecord)) -> Result<(), SubagentError> {
        let id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        let record = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(record) = state.records.get_mut(&id) else {
                return Err(SubagentError::NotFound);
            };
            mutate(record);
            record.clone()
        };
        self.shared.store.write_record(&record)
    }

    async fn cleanup(&mut self, rollback_taint: bool) {
        if let Some(task) = self.drain.take() {
            task.abort();
        }
        let mut handle = self.handle.take();
        if handle.is_none() {
            if let Some(slot) = self.slot.take() {
                handle = slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
            }
        }
        if let Some(handle) = handle {
            let _ = handle.shutdown().await;
        }
        if let Some(id) = self.agent_id.clone() {
            self.shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .records
                .remove(&id);
            let _ = self.shared.store.remove_record(&id);
        }
        self.guard.take();
        if rollback_taint && self.pinned && !self.accepted {
            let shared = Arc::clone(&self.shared);
            let _lock = shared.taint_lock.lock().await;
            let action = match self.checkpoint_id {
                Some(id) => self.lock_state().taint.release_kept(id),
                None => self.lock_state().taint.discard_pending(None),
            };
            self.pinned = false;
            if let PinRollback::Clear { preserve } = action {
                let _ = shared.parent.rollback_mark(preserve).await;
            }
        }
    }
}

fn stopped(call: &CancellationToken, caller: &CancellationToken, life: &CancellationToken) -> bool {
    call.is_cancelled() || caller.is_cancelled() || life.is_cancelled()
}

async fn until_stop<T>(
    call: &CancellationToken,
    caller: &CancellationToken,
    life: &CancellationToken,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, SubagentError> {
    tokio::select! {
        biased;
        _ = call.cancelled() => Err(SubagentError::Cancelled),
        _ = caller.cancelled() => Err(SubagentError::Cancelled),
        _ = life.cancelled() => Err(SubagentError::Cancelled),
        value = fut => Ok(value),
    }
}

fn host_err(err: HostError) -> SubagentError {
    SubagentError::Runtime(err.to_string())
}

fn utc_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn rollback_generation(shared: &Shared, written: u64) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.generation == written {
        state.generation = state.generation.saturating_sub(1);
    }
}

async fn note_followup_cancelled(
    accepted: &mut oneshot::Receiver<Result<(), String>>,
    shared: &Shared,
) -> bool {
    let gate = shared
        .gate
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(gate) = gate {
        if gate.pause_at == SpawnPause::CancelledAcceptBeforeClose {
            let release = gate.release.notified();
            tokio::pin!(release);
            gate.entered_count.fetch_add(1, Ordering::SeqCst);
            gate.entered.notify_waiters();
            release.await;
        }
    }
    accepted.close();
    matches!(accepted.try_recv(), Ok(Ok(())))
}

async fn park_wait_gate(
    gate: &SpawnTestGate,
    cancel: &CancellationToken,
    lifetime: &CancellationToken,
) -> Result<(), SubagentError> {
    gate.entered_count.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_waiters();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SubagentError::Cancelled),
        _ = lifetime.cancelled() => Err(SubagentError::ShuttingDown),
        _ = gate.release.notified() => Ok(()),
    }
}

fn cap_notice(text: &str) -> (String, bool) {
    if text.len() <= MAX_NOTICE_BYTES {
        return (text.to_string(), false);
    }
    let mut end = MAX_NOTICE_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn notice_from_outcome(
    outcome: &TurnOutcome,
    partial: &str,
) -> Option<(SubagentNoticeStatus, String)> {
    match outcome {
        TurnOutcome::Completed { final_text } => {
            Some((SubagentNoticeStatus::Completed, final_text.clone()))
        }
        TurnOutcome::Cancelled => {
            if partial.is_empty() {
                Some((SubagentNoticeStatus::Cancelled, CANCELLED_BODY.to_string()))
            } else {
                Some((SubagentNoticeStatus::Cancelled, partial.to_string()))
            }
        }
        TurnOutcome::Error { message } => Some((SubagentNoticeStatus::Failed, message.clone())),
        TurnOutcome::Empty => Some((
            SubagentNoticeStatus::Failed,
            "The model returned an empty response.".into(),
        )),
        TurnOutcome::StationarityEnded => Some((
            SubagentNoticeStatus::Failed,
            "The turn ended after repeated identical steps.".into(),
        )),
        TurnOutcome::MaxTurnsReached { limit } => Some((
            SubagentNoticeStatus::Failed,
            format!("The turn reached the maximum of {limit} steps."),
        )),
        TurnOutcome::Steered { .. } => None,
    }
}

fn aggregate_status(status: SubagentNoticeStatus) -> SubagentStatus {
    match status {
        SubagentNoticeStatus::Completed => SubagentStatus::Completed,
        SubagentNoticeStatus::Failed => SubagentStatus::Failed,
        SubagentNoticeStatus::Cancelled => SubagentStatus::Cancelled,
    }
}

fn settle_segment_status(
    shared: &Shared,
    view: &ChildView,
    agent_id: &str,
    prompt_id: &str,
    status: SubagentNoticeStatus,
) {
    let current = view.admission.running_prompt_id();
    let newer = current.as_ref().is_some_and(|id| id != prompt_id);
    if !newer {
        if view.admission.queued_pending() {
            view.set_live(SubagentStatus::Running, None);
            write_child_status(shared, agent_id, SubagentStatus::Running, None);
        } else {
            let terminal = aggregate_status(status);
            view.set_live(terminal, None);
            write_child_status(shared, agent_id, terminal, None);
            view.admission.clear_running();
        }
    }
    view.terminal_seq.fetch_add(1, Ordering::SeqCst);
    view.status_notify.notify_waiters();
}

fn resident_record(shared: &Shared, agent_id: &str) -> bool {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .records
        .get(agent_id)
        .is_some_and(|record| record.resident)
}

fn write_child_status(
    shared: &Shared,
    agent_id: &str,
    status: SubagentStatus,
    submission_id: Option<String>,
) {
    let record = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = state.records.get_mut(agent_id) else {
            return;
        };
        record.snapshot.status = status;
        if let Some(submission_id) = submission_id {
            record.snapshot.submission_id = Some(submission_id);
        }
        record.resident = true;
        record.reloadable = true;
        record.snapshot.resident = true;
        record.snapshot.reloadable = true;
        record.updated_at = utc_now();
        record.clone()
    };
    let _ = shared.store.write_record(&record);
}

async fn publish_parent_notice(
    shared: Arc<Shared>,
    view: Arc<ChildView>,
    draft: SubagentNoticeDraft,
) -> Result<(), ()> {
    let status = draft.status;
    let prompt_id = draft.submission_id.clone();
    let agent_id = draft.agent_id.clone();
    let status_shared = Arc::clone(&shared);
    let status_view = Arc::clone(&view);
    let (tx, rx) = oneshot::channel();
    shared
        .parent
        .cmd_tx
        .send(SessionCommand::AppendSubagentNotice {
            notice: draft,
            before_announce: Some(Box::new(move || {
                settle_segment_status(&status_shared, &status_view, &agent_id, &prompt_id, status);
            })),
            respond_to: tx,
        })
        .map_err(|_| ())?;
    match rx.await {
        Ok(Ok(_)) => Ok(()),
        _ => Err(()),
    }
}

async fn supervise_child(
    shared: Arc<Shared>,
    agent_id: String,
    mut events: SessionEventReceiver,
    gate: Arc<CommitGate>,
    view: Arc<ChildView>,
) {
    let mut buffered = Vec::new();
    loop {
        let notified = gate.notify.notified();
        tokio::pin!(notified);
        if gate.ready.load(Ordering::SeqCst) {
            break;
        }
        tokio::select! {
            biased;
            event = events.recv() => {
                match event {
                    Some(event) => buffered.push(event),
                    None => return,
                }
            }
            _ = &mut notified => {}
        }
    }
    let mut partial = String::new();
    let mut noticed = BTreeSet::new();
    for event in buffered {
        apply_child_event(&shared, &agent_id, &view, &mut partial, &mut noticed, event).await;
    }
    while let Some(event) = events.recv().await {
        apply_child_event(&shared, &agent_id, &view, &mut partial, &mut noticed, event).await;
    }
}

async fn apply_child_event(
    shared: &Arc<Shared>,
    agent_id: &str,
    view: &Arc<ChildView>,
    partial: &mut String,
    noticed: &mut BTreeSet<String>,
    event: SessionEvent,
) {
    match event {
        SessionEvent::PromptStarted { prompt_id, .. } => {
            partial.clear();
            view.admission.note_prompt_started(&prompt_id);
            view.set_live(SubagentStatus::Running, Some(prompt_id.clone()));
            if resident_record(shared, agent_id) {
                write_child_status(shared, agent_id, SubagentStatus::Running, Some(prompt_id));
            }
            view.status_notify.notify_waiters();
        }
        SessionEvent::PromptQueueState { .. } => {}
        SessionEvent::TextDelta { text } => {
            partial.push_str(&text);
        }
        SessionEvent::TurnEnded { prompt_id, outcome } => {
            let Some((status, message)) = notice_from_outcome(&outcome, partial) else {
                return;
            };
            if !noticed.insert(prompt_id.clone()) {
                return;
            }
            let (message, result_truncated) = cap_notice(&message);
            let draft = SubagentNoticeDraft {
                agent_id: agent_id.to_string(),
                status,
                submission_id: prompt_id.clone(),
                message,
                result_truncated,
            };
            loop {
                match publish_parent_notice(Arc::clone(shared), Arc::clone(view), draft.clone())
                    .await
                {
                    Ok(()) => break,
                    Err(()) => {
                        if shared.lifetime.is_cancelled() {
                            return;
                        }
                        tokio::task::yield_now().await;
                    }
                }
            }
            partial.clear();
        }
        SessionEvent::Usage { .. } => {}
        _ => {}
    }
}
