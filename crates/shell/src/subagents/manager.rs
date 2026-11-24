use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use protocol::{ConversationItem, SubagentNoticeDraft, SubagentNoticeStatus};
use tokio::sync::{oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    SubagentControl, SubagentDelivery, SubagentError, SubagentInterruptResult, SubagentListResult,
    SubagentListRow, SubagentSnapshot, SubagentSpawnResult, SubagentStatus, SubagentUpdate,
    SubagentWaitResult,
};

use super::config::{ChildConfigResolver, ChildSessionConfig, ReloadConfigError};
use super::factory::{ChildSessionFactory, SpawnPause, SpawnTestGate};
use super::store::{valid_agent_id, SubagentRecord, SubagentStore};
use crate::session::rewind_state::RewindAdmission;
use crate::session::{
    AdmissionMirror, FollowUpRoute, NoticeAnnounceHold, NoticeBoard, NoticePublishHold,
    ParentInputWatch, RewindState, SessionCommand, SessionEvent, SessionEventReceiver,
    SessionHandle, SessionStopHook, TurnOutcome, WeakSessionEventSender,
};
use crate::HostError;

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_NOTICE_BYTES: usize = 8 * 1024;
const QUEUE_PREFIX: &str = "The parent agent queued a follow-up task:";
const CANCELLED_BODY: &str = "The turn was cancelled.";
/// Shutdown cancels `lifetime` before the child can publish its terminal notice.
/// A rejected persist stays queued; this pause keeps that retry off a hot spin.
const NOTICE_RETRY_PAUSE: Duration = Duration::from_millis(50);

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;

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
const STOP_BUDGET: Duration = Duration::from_millis(10_000);
pub(crate) const SUBAGENT_TAINT_REASON: &str =
    "subagent uses an independent checkpoint; parent rewind cannot cover all of its changes";

#[derive(Clone)]
pub struct SubagentParent {
    session_id: String,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    events: WeakSessionEventSender,
    config_resolver: Arc<dyn ChildConfigResolver>,
    subagents_enabled: bool,
    rewind: Option<Arc<RewindState>>,
    before_delete: Arc<Mutex<Option<SessionStopHook>>>,
    notices: Arc<NoticeBoard>,
    parent_input: Arc<ParentInputWatch>,
    notice_hold: Arc<Mutex<Option<NoticePublishHold>>>,
    announce_hold: Arc<Mutex<Option<NoticeAnnounceHold>>>,
    changes: Option<Arc<crate::ChangesLedger>>,
}

impl SubagentParent {
    pub fn from_session(
        handle: &SessionHandle,
        config_resolver: Arc<dyn ChildConfigResolver>,
    ) -> Result<Self, SubagentError> {
        handle
            .file_op_lock()
            .ok_or_else(|| SubagentError::Runtime("session file lock unavailable".into()))?;
        let events = handle
            .event_sender()
            .ok_or_else(|| SubagentError::Runtime("session events unavailable".into()))?;
        Ok(Self {
            session_id: handle.session_id(),
            cmd_tx: handle.command_sender(),
            events,
            config_resolver,
            rewind: handle.rewind_state(),
            before_delete: Arc::clone(&handle.hub().before_delete),
            subagents_enabled: handle.subagents_enabled(),
            notices: handle.notice_board(),
            parent_input: handle.parent_input(),
            notice_hold: Arc::clone(&handle.hub().notice_hold),
            announce_hold: Arc::clone(&handle.hub().announce_hold),
            changes: handle.changes_ledger(),
        })
    }

    pub(crate) fn changes(&self) -> Option<Arc<crate::ChangesLedger>> {
        self.changes.clone()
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

/// Drops a pin mark. An open resident taints the parent turn on its own, so
/// this must not clear that mark while the agent is still open.
async fn rollback_pin(shared: &Shared, action: PinRollback) {
    let PinRollback::Clear { preserve } = action else {
        return;
    };
    if agents_open(shared) {
        return;
    }
    let _ = shared.parent.rollback_mark(preserve).await;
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

    pub async fn load(
        parent_path: PathBuf,
        resolver: &dyn ChildConfigResolver,
    ) -> Result<Self, SubagentError> {
        let store = SubagentStore::open(&parent_path)?;
        let stem = parent_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .ok_or_else(|| {
                SubagentError::Persistence("parent session path has no file stem".into())
            })?;
        let mut records = Vec::new();
        for path in store.list_meta_paths()? {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            let Some(agent_id) = name.strip_suffix(".meta.json") else {
                continue;
            };
            // Child transcripts live in this directory. Their chat sidecar is
            // `{session}.jsonl.meta.json`, which is not a subagent record.
            if !valid_agent_id(agent_id) {
                continue;
            }
            let bytes =
                std::fs::read(&path).map_err(|err| SubagentError::Persistence(err.to_string()))?;
            let record: SubagentRecord = serde_json::from_slice(&bytes)
                .map_err(|err| SubagentError::Persistence(err.to_string()))?;
            if record.version != 1 {
                return Err(SubagentError::Persistence(format!(
                    "unsupported subagent metadata version {}",
                    record.version
                )));
            }
            if record.parent_session_id != stem || record.snapshot.agent_id != agent_id {
                return Err(SubagentError::Persistence(
                    "subagent metadata does not belong to this parent".into(),
                ));
            }
            // A crash before child creation leaves Pending without a transcript.
            // Recovery persists it as Interrupted, so that exact tombstone must
            // remain valid on later boots without accepting resumable corruption.
            let uncommitted_tombstone = record.snapshot.status == SubagentStatus::Interrupted
                && !record.resident
                && !record.snapshot.resident
                && !record.reloadable
                && !record.snapshot.reloadable
                && record.snapshot.submission_id.is_none()
                && record.reload_failure.is_none()
                && record.snapshot.reload_failure.is_none();
            if record.snapshot.status != SubagentStatus::Pending
                && !uncommitted_tombstone
                && record.snapshot.session_path.is_none()
            {
                return Err(SubagentError::Persistence(
                    "subagent metadata is missing its session path".into(),
                ));
            }
            records.push(record);
        }
        for record in &mut records {
            normalize_recovered(record, resolver).await;
            record.resident = false;
            record.snapshot.resident = false;
            store.write_record(record)?;
        }
        Ok(Self { store, records })
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.store.directory().to_path_buf()
    }
}

async fn normalize_recovered(record: &mut SubagentRecord, resolver: &dyn ChildConfigResolver) {
    match record.snapshot.status {
        SubagentStatus::Pending | SubagentStatus::Running => {
            record.snapshot.status = SubagentStatus::Interrupted;
            record.reloadable = false;
            record.snapshot.reloadable = false;
        }
        SubagentStatus::Completed | SubagentStatus::Failed if record.reloadable => {
            match resolver.resolve(&record.creation_config).await {
                Ok(_config) => {
                    record.reload_failure = None;
                    record.snapshot.reload_failure = None;
                }
                Err(error) => note_record_reload_failure(record, error),
            }
        }
        // A resident Cancelled can accept another send only while that runtime
        // is still in this process. Crash recovery has already lost it.
        SubagentStatus::Cancelled => {
            record.reloadable = false;
            record.snapshot.reloadable = false;
        }
        _ => {}
    }
}

fn note_record_reload_failure(record: &mut SubagentRecord, error: ReloadConfigError) {
    record.reloadable = false;
    record.snapshot.reloadable = false;
    record.reload_failure = Some(error);
    record.snapshot.reload_failure = Some(error.as_str().to_string());
    record.updated_at = utc_now();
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
    /// Serialize actor starts and notice settlement through persistence and events.
    /// Writers take this before `Shared::state`; snapshot readers only take state.
    transition: Mutex<()>,
    live_status: Mutex<Option<SubagentStatus>>,
    live_submission: Mutex<Option<String>>,
    /// Segment whose task line the row shows. Not persisted. `None` until an accept.
    shown_segment: Mutex<Option<String>>,
    /// Only this segment may update tool activity. `None` means closed.
    tools_from: Mutex<Option<String>>,
    /// Latest `PromptStarted` id, including one that arrived before it was shown.
    last_started: Mutex<Option<String>>,
    terminal_seq: AtomicU64,
    status_notify: Notify,
}

impl ChildView {
    fn new(admission: Arc<AdmissionMirror>) -> Self {
        Self {
            admission,
            transition: Mutex::new(()),
            live_status: Mutex::new(None),
            live_submission: Mutex::new(None),
            shown_segment: Mutex::new(None),
            tools_from: Mutex::new(None),
            last_started: Mutex::new(None),
            terminal_seq: AtomicU64::new(0),
            status_notify: Notify::new(),
        }
    }

    fn set_live(&self, status: SubagentStatus, submission_id: Option<String>) {
        if let Some(submission_id) = submission_id {
            self.set_submission(submission_id);
        }
        *self
            .live_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(status);
    }

    fn set_submission(&self, submission_id: String) {
        *self
            .live_submission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(submission_id);
    }
}

struct Resident {
    handle: Option<SessionHandle>,
    events: Option<JoinHandle<()>>,
    /// Cancelled after a successful session shutdown so the supervisor can drain
    /// the terminal event and exit without waiting for every sender to drop.
    events_stop: CancellationToken,
    cmd: tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    view: Arc<ChildView>,
    stop_rx: Option<watch::Receiver<Option<Result<(), String>>>>,
    stop_failed: Option<String>,
}

struct ResidentFollowup<'a> {
    id: &'a str,
    message: &'a str,
    delivery: SubagentDelivery,
    captured_submission: Option<&'a str>,
    captured_live: Option<&'a str>,
    view: &'a ChildView,
}

struct ManagerState {
    generation: u64,
    reserved: usize,
    resident: usize,
    disk_total: usize,
    taint: TaintLedger,
    records: BTreeMap<String, SubagentRecord>,
    configs: BTreeMap<String, ChildSessionConfig>,
    runtimes: BTreeMap<String, Resident>,
    stopping: BTreeSet<String>,
    /// Ids in a creation or reload transaction. `trim_record_cache` keeps them.
    loading: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdmissionMode {
    Open,
    Barrier,
    Closed,
}

/// `owner` is who closed admission. Rewind reopens only while that owner is
/// still current. `Closed` is permanent and is never restored.
struct AdmissionGate {
    mode: AdmissionMode,
    owner: u64,
}

#[derive(Clone, Copy)]
enum StopKind {
    Close,
    Shutdown,
}

enum SendRoute {
    Resident,
    Reload,
}

enum StopWait {
    Ready(Result<(), String>),
    Watch(watch::Receiver<Option<Result<(), String>>>),
}

struct Shared {
    state: Arc<Mutex<ManagerState>>,
    parent: SubagentParent,
    factory: ChildSessionFactory,
    store: SubagentStore,
    gate: Mutex<Option<SpawnTestGate>>,
    live: Arc<AtomicUsize>,
    live_zero: Arc<Notify>,
    lifetime: CancellationToken,
    taint_lock: tokio::sync::Mutex<()>,
    stop_lock: tokio::sync::Mutex<()>,
    /// Per-agent mutexes. Lock this before `taint_lock`, `stop_lock`, or `state`.
    agent_locks: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    admission: Mutex<AdmissionGate>,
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

struct LiveGuard {
    live: Arc<AtomicUsize>,
    zero: Arc<Notify>,
}

impl LiveGuard {
    /// Increment before the task is spawned. A shutdown that already observed
    /// `live == 0` must not miss an attempt that starts creating an actor afterwards.
    fn acquire(shared: &Shared) -> Self {
        shared.live.fetch_add(1, Ordering::SeqCst);
        Self {
            live: Arc::clone(&shared.live),
            zero: Arc::clone(&shared.live_zero),
        }
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        if self.live.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.zero.notify_waiters();
        }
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
        let factory = factory.with_changes_if_absent(parent.changes());
        let disk_total = boot.records.len();
        let mut records = BTreeMap::new();
        for record in retain_hot_cache(boot.records) {
            records.insert(record.snapshot.agent_id.clone(), record);
        }
        let lifetime = CancellationToken::new();
        let shared = Arc::new(Shared {
            state: Arc::new(Mutex::new(ManagerState {
                generation: 1,
                reserved: 0,
                resident: 0,
                disk_total,
                taint: TaintLedger::default(),
                records,
                configs: BTreeMap::new(),
                runtimes: BTreeMap::new(),
                stopping: BTreeSet::new(),
                loading: BTreeSet::new(),
            })),
            parent,
            factory,
            store: boot.store,
            gate: Mutex::new(None),
            live: Arc::new(AtomicUsize::new(0)),
            live_zero: Arc::new(Notify::new()),
            lifetime: lifetime.clone(),
            taint_lock: tokio::sync::Mutex::new(()),
            stop_lock: tokio::sync::Mutex::new(()),
            agent_locks: Mutex::new(BTreeMap::new()),
            admission: Mutex::new(AdmissionGate {
                mode: AdmissionMode::Open,
                owner: 0,
            }),
            wait_hooks: Mutex::new(None),
        });
        install_parent_hooks(&shared);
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

    pub fn read_transcript(&self, id: &str) -> Result<Vec<ConversationItem>, SubagentError> {
        if !valid_agent_id(id) {
            return Err(SubagentError::NotFound);
        }
        let path = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(record) = state.records.get(id) {
                record.snapshot.session_path.clone()
            } else {
                drop(state);
                self.shared.store.read_record(id)?.snapshot.session_path
            }
        };
        let Some(path) = path else {
            return Err(transcript_unavailable());
        };
        read_transcript_file(self.shared.store.directory(), Path::new(&path))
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
        let Some(record) = state.records.get(id).cloned() else {
            drop(state);
            return self.lookup_disk(id);
        };
        let mut snap = record.snapshot.clone();
        if let Some(resident) = state.runtimes.get(id) {
            overlay_live(&mut snap, &resident.view);
        }
        Ok(snap)
    }

    pub async fn list(&self) -> Result<SubagentListResult, SubagentError> {
        let (records, truncated) = self.visible_records().await;
        let agents = records
            .into_iter()
            .map(|record| SubagentListRow {
                agent_id: record.snapshot.agent_id,
                status: record.snapshot.status,
                resident: record.resident,
                reloadable: record.reloadable,
                submission_id: record.snapshot.submission_id,
            })
            .collect();
        Ok(SubagentListResult { agents, truncated })
    }

    pub async fn snapshots(&self) -> Result<Vec<SubagentSnapshot>, SubagentError> {
        let (records, _) = self.visible_records().await;
        Ok(records.into_iter().map(|record| record.snapshot).collect())
    }

    #[cfg(test)]
    async fn pause_list_read_for_test(&self) {
        let gate = self.shared.gate.lock().unwrap().clone();
        if let Some(gate) = gate.filter(|gate| gate.pause_at == SpawnPause::BeforeListMerge) {
            let release = gate.release.notified();
            tokio::pin!(release);
            gate.entered.notify_one();
            release.await;
        }
    }

    /// Scan disk without blocking runtime publication, then copy memory and live
    /// views under one state lock. Every field belongs to the same snapshot.
    async fn visible_records(&self) -> (Vec<SubagentRecord>, bool) {
        let mut by_id = BTreeMap::new();
        if let Ok(paths) = self.shared.store.list_meta_paths() {
            for path in paths {
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(agent_id) = name.strip_suffix(".meta.json") else {
                    continue;
                };
                if !valid_agent_id(agent_id) {
                    continue;
                }
                let Ok(record) = self.shared.store.read_record(agent_id) else {
                    continue;
                };
                if record.parent_session_id != self.shared.parent.session_id
                    || record.snapshot.agent_id != agent_id
                {
                    continue;
                }
                by_id.insert(agent_id.to_string(), record);
            }
        }
        #[cfg(test)]
        self.pause_list_read_for_test().await;
        let records = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for record in state.records.values() {
                by_id.insert(record.snapshot.agent_id.clone(), record.clone());
            }
            for record in by_id.values_mut() {
                if let Some(resident) = state.runtimes.get(&record.snapshot.agent_id) {
                    overlay_live(&mut record.snapshot, &resident.view);
                }
            }
            by_id.into_values().collect()
        };
        take_visible(records)
    }

    pub async fn spawn(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        if !self.shared.parent.subagents_enabled {
            return Err(SubagentError::Runtime("subagents cannot spawn".into()));
        }
        ensure_admitting(&self.shared)?;
        let call = CancellationToken::new();
        let abort = CallAbort(call.clone());
        let (tx, rx) = oneshot::channel();
        let live = LiveGuard::acquire(&self.shared);
        if self.shared.lifetime.is_cancelled() || !admission_is_open(&self.shared) {
            return Err(SubagentError::ShuttingDown);
        }
        let shared = Arc::clone(&self.shared);
        let caller = cancel.clone();
        let call_for_task = call.clone();
        tokio::spawn(async move {
            let _live = live;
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
            if let Some(handle) = resident.handle.as_ref() {
                handle.set_subagent_accept_send_hold(hold);
            }
        }
    }

    pub fn set_resident_inject_pause(&self, agent_id: &str, pause: Option<crate::InjectTestPause>) {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(resident) = state.runtimes.get(agent_id) {
            if let Some(handle) = resident.handle.as_ref() {
                handle.set_inject_test_pause(pause);
            }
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
        if !valid_agent_id(id) {
            return Err(SubagentError::NotFound);
        }
        let agent_lock = agent_mutex(&self.shared, id);
        let _guard = agent_lock.lock_owned().await;
        if self.shared.lifetime.is_cancelled() {
            return Err(SubagentError::ShuttingDown);
        }
        if cancel.is_cancelled() {
            return Err(SubagentError::Cancelled);
        }
        ensure_admitting(&self.shared)?;
        match self.route_send(id)? {
            SendRoute::Resident => self.submit_resident(id, message, delivery, cancel).await,
            SendRoute::Reload => {
                self.detach_reload(id, message, delivery, cancel, _guard)
                    .await
            }
        }
    }

    fn route_send(&self, id: &str) -> Result<SendRoute, SubagentError> {
        let parent = self.shared.parent.session_id.clone();
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(record) = state.records.get(id) {
            if record.parent_session_id != parent {
                return Err(SubagentError::NotFound);
            }
            if state.stopping.contains(id) && state.runtimes.contains_key(id) {
                return Err(SubagentError::Runtime("subagent is stopping".into()));
            }
            if record.resident && state.runtimes.contains_key(id) {
                return Ok(SendRoute::Resident);
            }
            if record.reloadable {
                return Ok(SendRoute::Reload);
            }
            return Err(SubagentError::NotResumable(
                "subagent is not reloadable".into(),
            ));
        }
        drop(state);
        let record = self.shared.store.read_record(id)?;
        if record.parent_session_id != parent {
            return Err(SubagentError::NotFound);
        }
        if !record.reloadable {
            return Err(SubagentError::NotResumable(
                "subagent is not reloadable".into(),
            ));
        }
        Ok(SendRoute::Reload)
    }

    async fn submit_resident(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> Result<String, SubagentError> {
        let (cmd, admission, view) = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.stopping.contains(id) {
                return Err(SubagentError::Runtime("subagent is stopping".into()));
            }
            let resident = state.runtimes.get(id).ok_or_else(|| {
                SubagentError::NotResumable("subagent runtime is not resident".into())
            })?;
            (
                resident.cmd.clone(),
                Arc::clone(&resident.view.admission),
                Arc::clone(&resident.view),
            )
        };
        let mark = self.pin_followup(cancel).await;
        let (kept_id, charged) = match mark {
            Ok(checkpoint) => (Some(checkpoint), true),
            Err(err) => return Err(err),
        };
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
            SubagentDelivery::Steer => message.clone(),
        };
        let prompt_id = uuid::Uuid::now_v7().to_string();
        let (accept_tx, mut accept_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        // Capture the running turn before send. The prompt-started hook can publish
        // a new id before accept is observed; the shown segment is not that field.
        let (captured_submission, captured_live) = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let captured = state
                .records
                .get(id)
                .and_then(|record| record.snapshot.submission_id.clone());
            let live = view
                .live_submission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            (captured, live)
        };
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
            self.release_followup_pin(kept_id, charged).await;
            drop(done_rx);
            return Err(SubagentError::Runtime("session actor closed".into()));
        }
        let followup = ResidentFollowup {
            id,
            message: &message,
            delivery,
            captured_submission: captured_submission.as_deref(),
            captured_live: captured_live.as_deref(),
            view: &view,
        };
        if let Err(err) = self
            .pause_gate(SpawnPause::BeforeAcceptObserve, cancel)
            .await
        {
            self.keep_landed_followup(followup, &mut accept_rx, kept_id, charged)
                .await?;
            drop(done_rx);
            return Err(err);
        }
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::ShuttingDown),
            value = &mut accept_rx => Ok(value),
        };
        let submission = match outcome {
            Ok(Ok(Ok(submission))) => submission,
            Ok(Ok(Err(message))) => {
                self.release_followup_pin(kept_id, charged).await;
                drop(done_rx);
                return Err(SubagentError::Runtime(message));
            }
            Ok(Err(_)) => {
                self.release_followup_pin(kept_id, charged).await;
                drop(done_rx);
                return Err(SubagentError::Runtime("session actor closed".into()));
            }
            Err(err) => {
                self.keep_landed_followup(followup, &mut accept_rx, kept_id, charged)
                    .await?;
                drop(done_rx);
                return Err(err);
            }
        };
        drop(done_rx);
        self.record_resident_segment(followup, &submission)?;
        Ok(submission)
    }

    /// Cancel can win after the child has already accepted. The child still runs
    /// that text, so the shown segment has to move with it.
    async fn keep_landed_followup(
        &self,
        followup: ResidentFollowup<'_>,
        accept_rx: &mut oneshot::Receiver<Result<String, String>>,
        kept_id: Option<u64>,
        charged: bool,
    ) -> Result<(), SubagentError> {
        if let Some(submission) = note_followup_cancelled(accept_rx, &self.shared).await {
            self.record_resident_segment(followup, &submission)?;
        } else {
            self.release_followup_pin(kept_id, charged).await;
        }
        Ok(())
    }

    fn record_resident_segment(
        &self,
        followup: ResidentFollowup<'_>,
        returned_id: &str,
    ) -> Result<(), SubagentError> {
        let ResidentFollowup {
            id,
            message,
            delivery,
            captured_submission,
            captured_live,
            view,
        } = followup;
        let _transition = view
            .transition
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let shown = view
            .shown_segment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let last_started = view
            .last_started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let current = shown
            .clone()
            .or_else(|| captured_submission.map(str::to_string));
        let running =
            captured_submission == Some(returned_id) || captured_live == Some(returned_id);
        let open_segment = current.as_deref() != Some(returned_id) && !(shown.is_some() && running);
        let mut published = false;
        let record = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(record) = state.records.get_mut(id) else {
                return Err(SubagentError::NotFound);
            };
            if current.as_deref() == Some(returned_id) {
                record.snapshot.follow_up = Some(delivery);
                published = true;
            } else if open_segment {
                let started = utc_now();
                record.snapshot.task_line = task_line_from(message);
                record.snapshot.segment_started_at = Some(started.clone());
                record.snapshot.activity_name = None;
                record.snapshot.activity_summary = None;
                record.snapshot.follow_up = Some(delivery);
                record.updated_at = started;
                published = true;
            }
            record.clone()
        };
        if open_segment {
            *view
                .shown_segment
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(returned_id.to_string());
            *view
                .tools_from
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                if last_started.as_deref() == Some(returned_id) {
                    Some(returned_id.to_string())
                } else {
                    None
                };
        }
        let _ = self.shared.store.write_record(&record);
        if published {
            emit_subagent_updated(&self.shared, id);
        }
        Ok(())
    }

    async fn detach_reload(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
        guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<String, SubagentError> {
        let call = CancellationToken::new();
        let abort = CallAbort(call.clone());
        let (tx, rx) = oneshot::channel();
        let live = LiveGuard::acquire(&self.shared);
        if self.shared.lifetime.is_cancelled() || !admission_is_open(&self.shared) {
            return Err(SubagentError::ShuttingDown);
        }
        let shared = Arc::clone(&self.shared);
        let caller = cancel.clone();
        let call_for_task = call.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let _guard = guard;
            let _live = live;
            let result = run_reload(shared, caller, call_for_task, id, message, delivery).await;
            let _ = tx.send(result);
        });
        let result = match rx.await {
            Ok(result) => result,
            Err(_) => Err(SubagentError::Cancelled),
        };
        drop(abort);
        result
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
        // A notice consumed by another waiter must not start this budget over.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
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
                        tokio::time::sleep_until(deadline).await;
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
                rollback_pin(&shared, action).await;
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
                rollback_pin(&shared, action).await;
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
                rollback_pin(&shared, action).await;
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
                rollback_pin(&shared, action).await;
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
        rollback_pin(&shared, action).await;
    }

    pub async fn close_all(&self) -> Result<(), SubagentError> {
        dispatch_stop(Arc::clone(&self.shared), StopKind::Close).await
    }

    pub async fn shutdown(&self) -> Result<(), SubagentError> {
        dispatch_stop(Arc::clone(&self.shared), StopKind::Shutdown).await
    }

    fn lookup_disk(&self, id: &str) -> Result<SubagentSnapshot, SubagentError> {
        let record = self.shared.store.read_record(id)?;
        if record.parent_session_id != self.shared.parent.session_id {
            return Err(SubagentError::NotFound);
        }
        Ok(record.snapshot)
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

#[async_trait]
impl SubagentControl for SubagentManager {
    async fn spawn(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        SubagentManager::spawn(self, message, cancel).await
    }

    async fn send_message(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> Result<String, SubagentError> {
        SubagentManager::send_message(self, id, message, delivery, cancel).await
    }

    async fn wait(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<SubagentWaitResult, SubagentError> {
        SubagentManager::wait(self, timeout_ms, cancel).await
    }

    async fn interrupt(&self, id: &str) -> Result<SubagentInterruptResult, SubagentError> {
        SubagentManager::interrupt(self, id).await
    }

    async fn list(&self) -> Result<SubagentListResult, SubagentError> {
        SubagentManager::list(self).await
    }

    async fn close_all(&self) -> Result<(), SubagentError> {
        SubagentManager::close_all(self).await
    }

    async fn shutdown(&self) -> Result<(), SubagentError> {
        SubagentManager::shutdown(self).await
    }

    async fn snapshots(&self) -> Result<Vec<SubagentSnapshot>, SubagentError> {
        SubagentManager::snapshots(self).await
    }

    fn has_open_agents(&self) -> bool {
        SubagentManager::has_open_agents(self)
    }

    fn read_transcript(&self, id: &str) -> Result<Vec<ConversationItem>, SubagentError> {
        SubagentManager::read_transcript(self, id)
    }
}

fn try_reserve(shared: &Shared) -> Result<(SlotGuard, u64), SubagentError> {
    if !admission_is_open(shared) {
        return Err(SubagentError::ShuttingDown);
    }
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
    events_stop: Option<CancellationToken>,
    commit_gate: Option<Arc<CommitGate>>,
    child_view: Option<Arc<ChildView>>,
    child_cmd: Option<tokio::sync::mpsc::UnboundedSender<SessionCommand>>,
    pinned: bool,
    checkpoint_id: Option<u64>,
    accepted: bool,
    /// Submission id from accept. Kept when the metadata write fails.
    accepted_submission: Option<String>,
    config: Option<ChildSessionConfig>,
    preserve_record: bool,
    committed: bool,
    reload_path: Option<PathBuf>,
}

async fn run_spawn(
    shared: Arc<Shared>,
    caller: CancellationToken,
    call: CancellationToken,
    message: String,
) -> Result<SubagentSpawnResult, SubagentError> {
    let mut attempt = Attempt {
        shared: Arc::clone(&shared),
        guard: None,
        agent_id: None,
        handle: None,
        slot: None,
        drain: None,
        events_stop: None,
        commit_gate: None,
        child_view: None,
        child_cmd: None,
        pinned: false,
        checkpoint_id: None,
        accepted: false,
        accepted_submission: None,
        config: None,
        preserve_record: false,
        committed: false,
        reload_path: None,
    };
    let result = attempt.execute(&caller, &call, message).await;
    if result.is_err() {
        let rollback = matches!(result, Err(SubagentError::Cancelled));
        attempt.cleanup(rollback).await;
    }
    result
}

async fn run_reload(
    shared: Arc<Shared>,
    caller: CancellationToken,
    call: CancellationToken,
    id: String,
    message: String,
    delivery: SubagentDelivery,
) -> Result<String, SubagentError> {
    let mut attempt = Attempt {
        shared: Arc::clone(&shared),
        guard: None,
        agent_id: Some(id),
        handle: None,
        slot: None,
        drain: None,
        events_stop: None,
        commit_gate: None,
        child_view: None,
        child_cmd: None,
        pinned: false,
        checkpoint_id: None,
        accepted: false,
        accepted_submission: None,
        config: None,
        preserve_record: true,
        committed: false,
        reload_path: None,
    };
    let result = attempt
        .reload_detached(&call, &caller, message, delivery)
        .await;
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
    ) -> Result<SubagentSpawnResult, SubagentError> {
        let config = until_stop(
            call,
            caller,
            &self.shared.lifetime,
            self.shared.parent.snapshot(),
        )
        .await??;
        self.config = Some(config.clone());
        self.remember_pending(&config)?;
        self.pause(SpawnPause::BeforeTaint, call, caller).await?;
        self.mark(call, caller).await?;
        let (guard, generation) = acquire_slot(&self.shared, call, caller).await?;
        self.guard = Some(guard);
        self.create_child(config, call, caller).await?;
        self.pause(SpawnPause::AfterActorCreated, call, caller)
            .await?;
        self.subscribe()?;
        self.pause(SpawnPause::BeforeInitialSubmit, call, caller)
            .await?;
        self.accept_initial(message, None, call, caller).await?;
        self.pause(SpawnPause::AfterAcceptBeforeCommit, call, caller)
            .await?;
        self.commit(generation)
    }

    async fn execute_reload(
        &mut self,
        call: &CancellationToken,
        caller: &CancellationToken,
        config: ChildSessionConfig,
        message: String,
        follow_up: Option<SubagentDelivery>,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        self.mark(call, caller).await?;
        let (guard, generation) = acquire_slot(&self.shared, call, caller).await?;
        self.guard = Some(guard);
        self.reload_child(config, call, caller).await?;
        self.pause(SpawnPause::AfterActorCreated, call, caller)
            .await?;
        self.subscribe()?;
        self.pause(SpawnPause::BeforeInitialSubmit, call, caller)
            .await?;
        self.accept_initial(message, follow_up, call, caller)
            .await?;
        self.pause(SpawnPause::AfterAcceptBeforeCommit, call, caller)
            .await?;
        self.commit(generation)
    }

    async fn reload_detached(
        &mut self,
        call: &CancellationToken,
        caller: &CancellationToken,
        message: String,
        delivery: SubagentDelivery,
    ) -> Result<String, SubagentError> {
        self.stage_for_reload()?;
        let id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        let (memory, session_path, creation) = {
            let state = self.lock_state();
            let record = state.records.get(&id).ok_or(SubagentError::NotFound)?;
            let session_path = record
                .snapshot
                .session_path
                .clone()
                .ok_or_else(|| SubagentError::NotResumable("missing session path".into()))?;
            let creation = record.creation_config.clone();
            let memory = state.configs.get(&id).cloned();
            (memory, session_path, creation)
        };
        self.reload_path = Some(PathBuf::from(session_path));
        let config = if let Some(config) = memory {
            config
        } else {
            let resolved = until_stop(
                call,
                caller,
                &self.shared.lifetime,
                self.shared.parent.config_resolver.resolve(&creation),
            )
            .await?;
            match resolved {
                Ok(config) => config,
                Err(error) => {
                    let reason = error.to_string();
                    note_reload_failure(&self.shared, &id, error);
                    return Err(SubagentError::NotResumable(reason));
                }
            }
        };
        if let Err(error) = self
            .shared
            .parent
            .config_resolver
            .preflight_runtime(&config)
        {
            let reason = error.to_string();
            note_reload_failure(&self.shared, &id, error);
            return Err(SubagentError::NotResumable(reason));
        }
        self.config = Some(config.clone());
        let spawned = self
            .execute_reload(call, caller, config, message, Some(delivery))
            .await?;
        Ok(spawned.submission_id)
    }

    fn stage_for_reload(&mut self) -> Result<(), SubagentError> {
        let id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        let parent = self.shared.parent.session_id.clone();
        {
            let mut state = self.lock_state();
            if state.records.contains_key(&id) {
                let record = state.records.get(&id).ok_or(SubagentError::NotFound)?;
                if record.parent_session_id != parent {
                    return Err(SubagentError::NotFound);
                }
                if !record.reloadable {
                    return Err(SubagentError::NotResumable(
                        "subagent is not reloadable".into(),
                    ));
                }
                state.loading.insert(id);
                return Ok(());
            }
        }
        let record = self.shared.store.read_record(&id)?;
        if record.parent_session_id != parent {
            return Err(SubagentError::NotFound);
        }
        if !record.reloadable {
            return Err(SubagentError::NotResumable(
                "subagent is not reloadable".into(),
            ));
        }
        let mut state = self.lock_state();
        if let Some(existing) = state.records.get(&id) {
            if existing.parent_session_id != parent {
                return Err(SubagentError::NotFound);
            }
            if !existing.reloadable {
                return Err(SubagentError::NotResumable(
                    "subagent is not reloadable".into(),
                ));
            }
        } else {
            state.records.insert(id.clone(), record);
        }
        state.loading.insert(id);
        trim_record_cache(&mut state);
        Ok(())
    }

    async fn reload_child(
        &mut self,
        config: ChildSessionConfig,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let path = self
            .reload_path
            .clone()
            .ok_or_else(|| SubagentError::Runtime("child session path missing".into()))?;
        let factory = self.shared.factory.clone();
        let agent_id = self.agent_id.clone();
        let reloaded = factory.reload_with_id(config, path, agent_id);
        tokio::pin!(reloaded);
        let handle = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            result = &mut reloaded => result.map_err(host_err),
        }?;
        self.handle = Some(handle);
        Ok(())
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
                task_line: None,
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                follow_up: None,
            },
        };
        self.shared.store.write_record(&record)?;
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.disk_total = state.disk_total.saturating_add(1);
            state.records.insert(id.clone(), record);
            state.loading.insert(id.clone());
            trim_record_cache(&mut state);
        }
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
        rollback_pin(&self.shared, action).await;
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
        let agent_id = self.agent_id.clone();
        let created = {
            let create = factory.create_tracked_with_id(config, Arc::clone(&slot), agent_id);
            tokio::pin!(create);
            tokio::select! {
                biased;
                _ = call.cancelled() => Err(SubagentError::Cancelled),
                _ = caller.cancelled() => Err(SubagentError::Cancelled),
                _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
                result = &mut create => result.map_err(host_err),
            }
        };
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
            let _transition = hook_view
                .transition
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            write_child_status(
                &hook_shared,
                &hook_view,
                &hook_agent,
                SubagentStatus::Running,
                Some(prompt_id.to_string()),
                None,
            );
            emit_subagent_updated(&hook_shared, &hook_agent);
            hook_view.status_notify.notify_waiters();
        }));
        let shared = Arc::clone(&self.shared);
        let gate_for_task = Arc::clone(&gate);
        let view_for_task = Arc::clone(&view);
        let events_stop = CancellationToken::new();
        let stop_for_task = events_stop.clone();
        self.commit_gate = Some(gate);
        self.child_view = Some(view);
        self.child_cmd = Some(handle.command_sender());
        self.events_stop = Some(events_stop);
        self.drain = Some(tokio::spawn(async move {
            supervise_child(
                shared,
                agent_id,
                events,
                gate_for_task,
                view_for_task,
                stop_for_task,
            )
            .await;
        }));
        Ok(())
    }

    async fn accept_initial(
        &mut self,
        message: String,
        follow_up: Option<SubagentDelivery>,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        let prompt_text = if follow_up == Some(SubagentDelivery::Queue) {
            format!("{QUEUE_PREFIX}\n\n{message}")
        } else {
            message.clone()
        };
        let submitted = handle
            .submit_prompt(prompt_text)
            .map_err(SubagentError::Runtime)?;
        let mut accepted = submitted.accepted;
        if let Err(err) = self
            .pause(SpawnPause::BeforeAcceptObserve, call, caller)
            .await
        {
            return self
                .note_cancelled_accept(accepted, err, &message, follow_up)
                .await;
        }
        let outcome = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            value = &mut accepted => Ok(value),
        };
        match outcome {
            Ok(Ok(Ok(admitted))) => {
                self.record_accept(admitted, task_line_from(&message), follow_up)
            }
            Ok(Ok(Err(message))) => Err(SubagentError::Runtime(message)),
            Ok(Err(_)) => Err(SubagentError::Runtime("session actor closed".into())),
            Err(err) => {
                self.note_cancelled_accept(accepted, err, &message, follow_up)
                    .await
            }
        }
    }

    /// One metadata write. The message stays with the caller; only its task line is stored.
    fn record_accept(
        &mut self,
        submission_id: String,
        task_line: Option<String>,
        follow_up: Option<SubagentDelivery>,
    ) -> Result<(), SubagentError> {
        // Keep both if the metadata write fails: cleanup must still retain
        // the accepted input and identify it in the cancellation notice.
        self.accepted = true;
        self.accepted_submission = Some(submission_id.clone());
        let started = utc_now();
        let view = self.child_view.clone();
        let _transition = view.as_ref().map(|view| {
            view.transition
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        let tools_already_open = view.as_ref().is_some_and(|view| {
            view.tools_from
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_deref()
                == Some(submission_id.as_str())
        });
        self.update_record(|record| {
            record.snapshot.submission_id = Some(submission_id.clone());
            record.snapshot.status = SubagentStatus::Pending;
            record.snapshot.message = None;
            record.snapshot.result_truncated = false;
            record.snapshot.task_line = task_line;
            record.snapshot.segment_started_at = Some(started.clone());
            record.snapshot.activity_name = None;
            record.snapshot.activity_summary = None;
            record.snapshot.follow_up = follow_up;
            record.updated_at = started;
        })?;
        if let Some(view) = &view {
            *view
                .shown_segment
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(submission_id);
            if !tools_already_open {
                *view
                    .tools_from
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            }
        }
        if let Some(id) = self.agent_id.clone() {
            emit_subagent_updated(&self.shared, &id);
        }
        Ok(())
    }

    /// The child sending `Ok` is the linearization point, even if cancel won the select.
    /// `close` leaves a value sent before it visible to `try_recv` and rejects a later send.
    async fn note_cancelled_accept(
        &mut self,
        mut accepted: oneshot::Receiver<Result<String, String>>,
        err: SubagentError,
        message: &str,
        follow_up: Option<SubagentDelivery>,
    ) -> Result<(), SubagentError> {
        self.park_spawn_gate(SpawnPause::CancelledAcceptBeforeClose)
            .await;
        accepted.close();
        self.park_spawn_gate(SpawnPause::CancelledAcceptAfterClose)
            .await;
        match accepted.try_recv() {
            Ok(Ok(admitted)) => {
                self.record_accept(admitted, task_line_from(message), follow_up)?;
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
            record.reload_failure = None;
            record.snapshot.reload_failure = None;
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
        let events_stop = self
            .events_stop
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
        let commit_gate = self.commit_gate.take();
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let generation_changed = state.generation != generation;
            let already_resident = state.runtimes.contains_key(&id);
            if generation_changed || already_resident {
                let current = state.records.get(&id).cloned();
                drop(state);
                if let Some(current) = current {
                    let _ = self.shared.store.write_record(&current);
                }
                self.handle = Some(handle);
                self.drain = Some(events);
                self.events_stop = Some(events_stop);
                self.child_cmd = Some(cmd);
                self.child_view = Some(view);
                self.commit_gate = commit_gate;
                if generation_changed {
                    return Err(SubagentError::Cancelled);
                }
                return Err(SubagentError::Runtime(
                    "subagent runtime already exists".into(),
                ));
            }
            state.loading.remove(&id);
            state.reserved = state.reserved.saturating_sub(1);
            state.resident += 1;
            if let Some(guard) = self.guard.as_ref() {
                guard.disarm();
            }
            if let Some(config) = self.config.clone() {
                state.configs.insert(id.clone(), config);
            }
            state.records.insert(id.clone(), running.clone());
            state.runtimes.insert(
                id.clone(),
                Resident {
                    handle: Some(handle),
                    events: Some(events),
                    events_stop,
                    cmd,
                    view,
                    stop_rx: None,
                    stop_failed: None,
                },
            );
            trim_record_cache(&mut state);
            self.committed = true;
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
        // Accept already wrote the prompt into the child log. Dropping the
        // uncommitted runtime must not leave the previous Completed row.
        if self.preserve_record && self.accepted && !self.committed {
            self.record_cancelled_reload().await;
        }
        if let Some(id) = self.agent_id.clone() {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.loading.remove(&id);
            if !self.preserve_record {
                if state.records.remove(&id).is_some() {
                    state.disk_total = state.disk_total.saturating_sub(1);
                }
                state.configs.remove(&id);
                trim_record_cache(&mut state);
                drop(state);
                let _ = self.shared.store.remove_record(&id);
            } else {
                trim_record_cache(&mut state);
            }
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
            rollback_pin(&shared, action).await;
        }
    }

    /// The accepted reload never became resident. Record the cancelled segment
    /// and keep the row, but do not offer it for another reload.
    async fn record_cancelled_reload(&self) {
        let Some(id) = self.agent_id.clone() else {
            return;
        };
        let recorded = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .records
                .get(&id)
                .and_then(|record| record.snapshot.submission_id.clone())
        };
        let Some(submission_id) = recorded.or_else(|| self.accepted_submission.clone()) else {
            return;
        };
        let shared = Arc::clone(&self.shared);
        loop {
            let notify_shared = Arc::clone(&shared);
            let notify_id = id.clone();
            let (tx, rx) = oneshot::channel();
            let sent = shared
                .parent
                .cmd_tx
                .send(SessionCommand::AppendSubagentNotice {
                    notice: SubagentNoticeDraft {
                        agent_id: id.clone(),
                        status: SubagentNoticeStatus::Cancelled,
                        submission_id: submission_id.clone(),
                        message: CANCELLED_BODY.to_string(),
                        result_truncated: false,
                    },
                    before_announce: Some(Box::new(move || {
                        mark_uncommitted_reload_cancelled(&notify_shared, &notify_id);
                    })),
                    respond_to: tx,
                });
            if sent.is_err() {
                mark_uncommitted_reload_cancelled(&shared, &id);
                return;
            }
            match rx.await {
                Ok(Ok(_)) => return,
                Ok(Err(_)) | Err(_) => tokio::time::sleep(NOTICE_RETRY_PAUSE).await,
            }
        }
    }
}

fn mark_uncommitted_reload_cancelled(shared: &Shared, id: &str) {
    let record = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = state.records.get_mut(id) else {
            return;
        };
        record.snapshot.status = SubagentStatus::Cancelled;
        record.snapshot.follow_up = None;
        record.snapshot.reloadable = false;
        record.snapshot.resident = false;
        record.reloadable = false;
        record.resident = false;
        record.updated_at = utc_now();
        record.clone()
    };
    let _ = shared.store.write_record(&record);
    emit_subagent_updated(shared, id);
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

fn task_line_from(message: &str) -> Option<String> {
    let line = message.lines().next()?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn clear_child_activity(shared: &Shared, agent_id: &str) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(record) = state.records.get_mut(agent_id) else {
        return;
    };
    record.snapshot.activity_name = None;
    record.snapshot.activity_summary = None;
}

fn record_child_activity(shared: &Shared, agent_id: &str, name: String, summary: String) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(record) = state.records.get_mut(agent_id) else {
        return;
    };
    record.snapshot.activity_name = Some(name);
    record.snapshot.activity_summary = Some(summary);
}

async fn note_followup_cancelled(
    accepted: &mut oneshot::Receiver<Result<String, String>>,
    shared: &Shared,
) -> Option<String> {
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
    match accepted.try_recv() {
        Ok(Ok(submission)) => Some(submission),
        _ => None,
    }
}

async fn park_wait_gate(
    gate: &SpawnTestGate,
    cancel: &CancellationToken,
    lifetime: &CancellationToken,
) -> Result<(), SubagentError> {
    let release = gate.release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    gate.entered_count.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_waiters();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SubagentError::Cancelled),
        _ = lifetime.cancelled() => Err(SubagentError::ShuttingDown),
        _ = &mut release => Ok(()),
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

/// Internal session shutdown is not a model failure. Keep the row, but do not
/// offer the unfinished turn for another reload.
fn mark_unfinished_stop(shared: &Shared, view: &ChildView, agent_id: &str) {
    let _transition = view
        .transition
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let record = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = state.records.get_mut(agent_id) else {
            view.set_live(SubagentStatus::Interrupted, None);
            return;
        };
        if !record.resident {
            return;
        }
        view.set_live(SubagentStatus::Interrupted, None);
        record.snapshot.status = SubagentStatus::Interrupted;
        record.snapshot.follow_up = None;
        record.reloadable = false;
        record.snapshot.reloadable = false;
        record.updated_at = utc_now();
        record.clone()
    };
    let _ = shared.store.write_record(&record);
    emit_subagent_updated(shared, agent_id);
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
        TurnOutcome::Error { message } if message == crate::session::SHUTDOWN_TURN_ERROR => None,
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
    summary: Option<(String, bool)>,
) {
    // Keep the freshness check and publication together. A newer actor
    // start must either precede this check or publish after this settlement.
    let _transition = view
        .transition
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if segment_still_current(view, prompt_id) {
        let status = if view.admission.queued_pending() {
            SubagentStatus::Running
        } else {
            aggregate_status(status)
        };
        write_child_status(
            shared,
            view,
            agent_id,
            status,
            Some(prompt_id.to_string()),
            summary,
        );
    }
    view.terminal_seq.fetch_add(1, Ordering::SeqCst);
    view.status_notify.notify_waiters();
    emit_subagent_updated(shared, agent_id);
}

fn segment_still_current(view: &ChildView, prompt_id: &str) -> bool {
    let admission = view.admission.running_prompt_id();
    if admission
        .as_deref()
        .is_some_and(|current| current != prompt_id)
    {
        return false;
    }
    let published = view
        .live_submission
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    published
        .as_deref()
        .is_none_or(|current| current == prompt_id)
}

fn overlay_live(snapshot: &mut SubagentSnapshot, view: &ChildView) {
    if let Some(status) = *view
        .live_status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        snapshot.status = status;
    }
    if let Some(submission) = view
        .live_submission
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        snapshot.submission_id = Some(submission);
    }
}

fn status_is_terminal(status: SubagentStatus) -> bool {
    matches!(
        status,
        SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Cancelled
    )
}

/// Caller holds `view.transition`, including while the metadata is persisted.
fn write_child_status(
    shared: &Shared,
    view: &ChildView,
    agent_id: &str,
    status: SubagentStatus,
    submission_id: Option<String>,
    summary: Option<(String, bool)>,
) {
    let record = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A turn already queued when stop begins must not publish Running.
        // Remember its submission id so the later terminal row is not the previous one.
        if state.stopping.contains(agent_id) && !status_is_terminal(status) {
            let Some(submission_id) = submission_id else {
                return;
            };
            view.set_submission(submission_id.clone());
            let Some(record) = state.records.get_mut(agent_id) else {
                return;
            };
            if !record.resident {
                return;
            }
            record.snapshot.submission_id = Some(submission_id);
            record.updated_at = utc_now();
            record.clone()
        } else {
            let Some(record) = state.records.get_mut(agent_id) else {
                view.set_live(status, submission_id);
                return;
            };
            if !record.resident {
                view.set_live(status, submission_id);
                return;
            }
            // Publish under the state lock so lookup and list cannot see a new id
            // with the previous status, or the reverse.
            view.set_live(status, submission_id.clone());
            record.snapshot.status = status;
            if status_is_terminal(status) {
                record.snapshot.follow_up = None;
            }
            if let Some(submission_id) = submission_id {
                record.snapshot.submission_id = Some(submission_id);
            }
            if let Some((message, truncated)) = summary {
                record.snapshot.message = Some(message);
                record.snapshot.result_truncated = truncated;
            }
            record.resident = true;
            record.reloadable = true;
            record.snapshot.resident = true;
            record.snapshot.reloadable = true;
            record.updated_at = utc_now();
            record.clone()
        }
    };
    let _ = shared.store.write_record(&record);
}

async fn publish_parent_notice(
    shared: Arc<Shared>,
    view: Arc<ChildView>,
    draft: SubagentNoticeDraft,
) -> Result<(), NoticeSend> {
    let status = draft.status;
    let prompt_id = draft.submission_id.clone();
    let agent_id = draft.agent_id.clone();
    let summary = (draft.message.clone(), draft.result_truncated);
    let status_shared = Arc::clone(&shared);
    let status_view = Arc::clone(&view);
    let (tx, rx) = oneshot::channel();
    shared
        .parent
        .cmd_tx
        .send(SessionCommand::AppendSubagentNotice {
            notice: draft,
            before_announce: Some(Box::new(move || {
                settle_segment_status(
                    &status_shared,
                    &status_view,
                    &agent_id,
                    &prompt_id,
                    status,
                    Some(summary),
                );
            })),
            respond_to: tx,
        })
        .map_err(|_| NoticeSend::Closed)?;
    match rx.await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(_)) | Err(_) => Err(NoticeSend::Rejected),
    }
}

enum NoticeSend {
    /// The parent actor is gone. Retrying cannot persist the notice.
    Closed,
    /// Persist or the reply failed. The parent channel is still open.
    Rejected,
}

async fn supervise_child(
    shared: Arc<Shared>,
    agent_id: String,
    mut events: SessionEventReceiver,
    gate: Arc<CommitGate>,
    view: Arc<ChildView>,
    stop: CancellationToken,
) {
    let mut buffered = Vec::new();
    loop {
        let notified = gate.notify.notified();
        tokio::pin!(notified);
        if gate.ready.load(Ordering::SeqCst) || stop.is_cancelled() {
            break;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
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
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                while let Ok(event) = events.try_recv() {
                    apply_child_event(&shared, &agent_id, &view, &mut partial, &mut noticed, event)
                        .await;
                }
                return;
            }
            event = events.recv() => {
                match event {
                    Some(event) => {
                        apply_child_event(
                            &shared,
                            &agent_id,
                            &view,
                            &mut partial,
                            &mut noticed,
                            event,
                        )
                        .await;
                    }
                    None => return,
                }
            }
        }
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
    // The snapshot gate below can drop a tool. The mirror is the child stream.
    mirror_child_display(shared, agent_id, &event);
    match event {
        SessionEvent::PromptStarted { prompt_id, .. } => {
            partial.clear();
            // The actor's synchronous hook owns Running and the submission id.
            // Buffered events can lag behind several newer actor turns, so
            // only announce the current snapshot after the commit gate opens.
            let _transition = view
                .transition
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let shown = view
                .shown_segment
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            *view
                .last_started
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prompt_id.clone());
            if shown.is_none() || shown.as_deref() == Some(prompt_id.as_str()) {
                *view
                    .tools_from
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prompt_id);
                clear_child_activity(shared, agent_id);
                emit_subagent_updated(shared, agent_id);
                view.status_notify.notify_waiters();
            }
        }
        SessionEvent::PromptQueueState { .. } => {}
        SessionEvent::TextDelta { text } => {
            partial.push_str(&text);
        }
        SessionEvent::TurnEnded { prompt_id, outcome } => {
            if matches!(
                &outcome,
                TurnOutcome::Error { message } if message == crate::session::SHUTDOWN_TURN_ERROR
            ) {
                mark_unfinished_stop(shared, view, agent_id);
                return;
            }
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
                    Err(NoticeSend::Closed) => return,
                    Err(NoticeSend::Rejected) => {
                        tokio::time::sleep(NOTICE_RETRY_PAUSE).await;
                    }
                }
            }
            partial.clear();
        }
        SessionEvent::Usage { .. } => {}
        SessionEvent::ToolStarted { name, summary, .. } => {
            let _transition = view
                .transition
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let tools_from = view
                .tools_from
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let shown = view
                .shown_segment
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let open = match (&tools_from, &shown) {
                (Some(tools), Some(shown)) => tools == shown,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if !open {
                return;
            }
            record_child_activity(shared, agent_id, name, summary);
            emit_subagent_updated(shared, agent_id);
        }
        _ => {}
    }
}

fn mirror_child_display(shared: &Shared, agent_id: &str, event: &SessionEvent) {
    if !mirrored_child_event(event) {
        return;
    }
    let _ = shared.parent.events.send(SessionEvent::SubagentTranscript {
        agent_id: agent_id.to_string(),
        event: Box::new(event.clone()),
    });
}

fn mirrored_child_event(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::PromptStarted { .. }
            | SessionEvent::TextDelta { .. }
            | SessionEvent::ReasoningDelta { .. }
            | SessionEvent::ToolCallPrepared { .. }
            | SessionEvent::ToolStarted { .. }
            | SessionEvent::ToolFinished { .. }
            | SessionEvent::TurnEnded { .. }
    )
}

fn transcript_unavailable() -> SubagentError {
    SubagentError::Persistence("transcript unavailable".into())
}

const TRANSCRIPT_LINE_MAX: usize = 16 * 1024 * 1024;

fn read_transcript_file(store: &Path, path: &Path) -> Result<Vec<ConversationItem>, SubagentError> {
    let checked = checked_transcript_path(store, path)?;
    #[cfg(unix)]
    let file = match tools::open_snapshot_nofollow(store, &checked) {
        Ok(tools::SnapshotOpen::File(file)) => file,
        _ => return Err(transcript_unavailable()),
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(&checked).map_err(|_| transcript_unavailable())?;
    let mut reader = std::io::BufReader::new(file);
    let mut buf = Vec::new();
    let mut items = Vec::new();
    let mut saw_content = false;
    let mut header_pending = true;
    loop {
        buf.clear();
        let mut limited = reader.by_ref().take((TRANSCRIPT_LINE_MAX + 2) as u64);
        let n = limited
            .read_until(b'\n', &mut buf)
            .map_err(|_| transcript_unavailable())?;
        if n == 0 {
            break;
        }
        let has_newline = buf.last() == Some(&b'\n');
        if !has_newline || buf.len() > TRANSCRIPT_LINE_MAX + 2 {
            return Err(transcript_unavailable());
        }
        let mut end = buf.len() - 1;
        if end > 0 && buf[end - 1] == b'\r' {
            end -= 1;
        }
        if end > TRANSCRIPT_LINE_MAX {
            return Err(transcript_unavailable());
        }
        let text = std::str::from_utf8(&buf[..end]).map_err(|_| transcript_unavailable())?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_content = true;
        if header_pending {
            header_pending = false;
            if let Some(version) = schema_header_version(trimmed) {
                if version > chat::JSONL_SCHEMA_VERSION {
                    return Err(transcript_unavailable());
                }
                continue;
            }
        }
        let item = serde_json::from_str::<ConversationItem>(trimmed)
            .map_err(|_| transcript_unavailable())?;
        items.push(item);
    }
    if !saw_content {
        return Err(transcript_unavailable());
    }
    Ok(items)
}

fn schema_header_version(trimmed: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = value.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let version = obj.get("schema_version")?.as_u64()?;
    u32::try_from(version).ok()
}

/// `subagents`, the store directory, and every component of `path` below the store.
/// Ancestors above `subagents` are not walked. A symlink is not opened.
///
/// `symlink_metadata` on the store alone still follows an intermediate
/// `subagents` link, so that directory is checked first.
fn checked_transcript_path(store: &Path, path: &Path) -> Result<PathBuf, SubagentError> {
    let Some(subagents) = store.parent() else {
        return Err(transcript_unavailable());
    };
    if subagents.as_os_str().is_empty() {
        return Err(transcript_unavailable());
    }
    reject_symlink_dir(subagents)?;
    reject_symlink_dir(store)?;
    let below = components_inside_store(store, path)?;
    let mut acc = store.to_path_buf();
    for (index, part) in below.iter().enumerate() {
        acc.push(part);
        let meta = std::fs::symlink_metadata(&acc).map_err(|_| transcript_unavailable())?;
        if meta.file_type().is_symlink() {
            return Err(transcript_unavailable());
        }
        let last = index + 1 == below.len();
        if last && !meta.is_file() {
            return Err(transcript_unavailable());
        }
        if !last && !meta.is_dir() {
            return Err(transcript_unavailable());
        }
    }
    Ok(acc)
}

fn reject_symlink_dir(path: &Path) -> Result<(), SubagentError> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| transcript_unavailable())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(transcript_unavailable());
    }
    Ok(())
}

fn components_inside_store(
    store: &Path,
    path: &Path,
) -> Result<Vec<std::ffi::OsString>, SubagentError> {
    let mut store_parts = store.components();
    let mut path_parts = path.components();
    loop {
        match (store_parts.next(), path_parts.next()) {
            (Some(left), Some(right)) if left == right => {}
            (None, Some(component)) => {
                let mut below = Vec::new();
                push_store_component(&mut below, component)?;
                for component in path_parts {
                    push_store_component(&mut below, component)?;
                }
                if below.is_empty() {
                    return Err(transcript_unavailable());
                }
                return Ok(below);
            }
            _ => return Err(transcript_unavailable()),
        }
    }
}

fn push_store_component(
    below: &mut Vec<std::ffi::OsString>,
    component: std::path::Component<'_>,
) -> Result<(), SubagentError> {
    match component {
        std::path::Component::Normal(part) => {
            below.push(part.to_os_string());
            Ok(())
        }
        _ => Err(transcript_unavailable()),
    }
}

fn ensure_admitting(shared: &Shared) -> Result<(), SubagentError> {
    if shared.lifetime.is_cancelled() || !admission_is_open(shared) {
        return Err(SubagentError::ShuttingDown);
    }
    Ok(())
}

fn admission_is_open(shared: &Shared) -> bool {
    shared
        .admission
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .mode
        == AdmissionMode::Open
}

fn admission_gate(shared: &Shared) -> MutexGuard<'_, AdmissionGate> {
    shared
        .admission
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Takes ownership only from `Open`. A barrier or permanent close already
/// belongs to someone else, so rewind must not adopt it.
fn close_admission_for_rewind(shared: &Shared) -> Option<u64> {
    let mut gate = admission_gate(shared);
    if gate.mode != AdmissionMode::Open {
        return None;
    }
    gate.owner = gate.owner.wrapping_add(1);
    gate.mode = AdmissionMode::Barrier;
    Some(gate.owner)
}

fn claim_stop_admission(shared: &Shared, kind: StopKind) -> u64 {
    let mut gate = admission_gate(shared);
    gate.owner = gate.owner.wrapping_add(1);
    match kind {
        StopKind::Shutdown => gate.mode = AdmissionMode::Closed,
        StopKind::Close => {
            if gate.mode != AdmissionMode::Closed {
                gate.mode = AdmissionMode::Barrier;
            }
        }
    }
    gate.owner
}

fn restore_owned_admission(shared: &Shared, owner: u64) {
    let mut gate = admission_gate(shared);
    if gate.mode == AdmissionMode::Closed || gate.owner != owner {
        return;
    }
    gate.mode = AdmissionMode::Open;
}

fn bump_generation(shared: &Shared) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.generation = state.generation.saturating_add(1);
}

fn agent_mutex(shared: &Shared, id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = shared
        .agent_locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .entry(id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

async fn wait_live_drained(shared: &Shared, started: Instant) -> Result<(), String> {
    loop {
        if shared.live.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        let notified = shared.live_zero.notified();
        tokio::pin!(notified);
        let _ = notified.as_mut().enable();
        if shared.live.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        let remaining = STOP_BUDGET.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            if shared.live.load(Ordering::SeqCst) == 0 {
                return Ok(());
            }
            return Err("in-flight subagent attempt did not finish".into());
        }
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep(remaining) => {
                if shared.live.load(Ordering::SeqCst) == 0 {
                    return Ok(());
                }
                return Err("in-flight subagent attempt did not finish".into());
            }
        }
    }
}

fn agents_open(shared: &Shared) -> bool {
    let state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.reserved.saturating_add(state.resident) > 0
}

fn install_parent_hooks(shared: &Arc<Shared>) {
    if let Some(rewind) = shared.parent.rewind.clone() {
        let probe = Arc::downgrade(shared);
        rewind.set_open_agents_probe(Arc::new(move || {
            probe.upgrade().is_some_and(|shared| agents_open(&shared))
        }));
        let close_shared = Arc::downgrade(shared);
        let restore_shared = Arc::downgrade(shared);
        let cancel_shared = Arc::downgrade(shared);
        let rewind_owner = Arc::new(Mutex::new(None::<u64>));
        let close_owner = Arc::clone(&rewind_owner);
        let restore_owner = Arc::clone(&rewind_owner);
        rewind.set_admission(Some(RewindAdmission {
            close: Arc::new(move || {
                if let Some(shared) = close_shared.upgrade() {
                    let claimed = close_admission_for_rewind(&shared);
                    *close_owner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = claimed;
                }
            }),
            restore: Arc::new(move || {
                if let Some(shared) = restore_shared.upgrade() {
                    let claimed = restore_owner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take();
                    if let Some(claimed) = claimed {
                        restore_owned_admission(&shared, claimed);
                    }
                }
            }),
            cancel_uncommitted: Arc::new(move || {
                let shared = cancel_shared.upgrade();
                Box::pin(async move {
                    if let Some(shared) = shared {
                        bump_generation(&shared);
                    }
                    Ok(())
                })
            }),
        }));
    }
    let delete_shared = Arc::downgrade(shared);
    *shared
        .parent
        .before_delete
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(move || {
        let shared = delete_shared.upgrade();
        Box::pin(async move {
            let Some(shared) = shared else {
                return Ok(());
            };
            stop_batch(shared, StopKind::Shutdown)
                .await
                .map_err(|err| err.to_string())
        })
    }));
}

fn record_tier(record: &SubagentRecord) -> u8 {
    if record.resident {
        0
    } else if record.reload_failure.is_some() {
        1
    } else if record.reloadable {
        2
    } else {
        3
    }
}

/// Lower sorts out of the cache first. A reload failure stays ahead of both
/// plain tombstones and healthy reloadable rows so the full cache can still show it.
fn trim_class(record: &SubagentRecord) -> u8 {
    if record.reload_failure.is_some() {
        2
    } else if record.reloadable {
        1
    } else {
        0
    }
}

fn sort_visible_records(records: &mut [SubagentRecord]) {
    records.sort_by(|left, right| {
        record_tier(left)
            .cmp(&record_tier(right))
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.snapshot.agent_id.cmp(&right.snapshot.agent_id))
    });
}

/// Keep every resident, then fill the remaining rows with reloadable agents
/// and only then the newest non-reloadable tombstones.
fn take_visible(mut records: Vec<SubagentRecord>) -> (Vec<SubagentRecord>, bool) {
    sort_visible_records(&mut records);
    let resident_count = records.iter().filter(|record| record.resident).count();
    let keep = resident_count.max(MAX_LIST_ROWS.min(records.len()));
    let truncated = records.len() > keep;
    records.truncate(keep);
    (records, truncated)
}

fn retain_hot_cache(records: Vec<SubagentRecord>) -> Vec<SubagentRecord> {
    take_visible(records).0
}

fn trim_record_cache(state: &mut ManagerState) {
    while state.records.len() > MAX_LIST_ROWS {
        let victim = state
            .records
            .iter()
            .filter(|(id, record)| {
                !record.resident
                    && !state.runtimes.contains_key(*id)
                    && !state.loading.contains(*id)
            })
            .min_by(|left, right| {
                trim_class(left.1)
                    .cmp(&trim_class(right.1))
                    .then_with(|| left.1.updated_at.cmp(&right.1.updated_at))
                    .then_with(|| left.0.cmp(right.0))
            })
            .map(|(id, _)| id.clone());
        let Some(victim) = victim else {
            break;
        };
        state.records.remove(&victim);
    }
}

fn note_reload_failure(shared: &Shared, id: &str, error: ReloadConfigError) {
    let present = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(record) = state.records.get_mut(id) {
            note_record_reload_failure(record, error);
            let record = record.clone();
            drop(state);
            let _ = shared.store.write_record(&record);
            true
        } else {
            drop(state);
            let Ok(mut record) = shared.store.read_record(id) else {
                return;
            };
            note_record_reload_failure(&mut record, error);
            let _ = shared.store.write_record(&record);
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.records.insert(id.to_string(), record);
            trim_record_cache(&mut state);
            state.records.contains_key(id)
        }
    };
    if present {
        emit_subagent_updated(shared, id);
    }
}

async fn acquire_slot(
    shared: &Arc<Shared>,
    call: &CancellationToken,
    caller: &CancellationToken,
) -> Result<(SlotGuard, u64), SubagentError> {
    loop {
        if let Some(err) = attempt_cancelled(call, caller, &shared.lifetime) {
            return Err(err);
        }
        match try_reserve(shared) {
            Ok(slot) => return Ok(slot),
            Err(SubagentError::CapacityExceeded) => {}
            Err(err) => return Err(err),
        }
        let candidate = {
            let _lock = shared.stop_lock.lock().await;
            match try_reserve(shared) {
                Ok(slot) => return Ok(slot),
                Err(SubagentError::CapacityExceeded) => oldest_idle(shared),
                Err(err) => return Err(err),
            }
        };
        let Some(id) = candidate else {
            return Err(SubagentError::CapacityExceeded);
        };
        if !unload_if_still_idle(shared, &id, call, caller).await? {
            continue;
        }
    }
}

fn attempt_cancelled(
    call: &CancellationToken,
    caller: &CancellationToken,
    lifetime: &CancellationToken,
) -> Option<SubagentError> {
    if call.is_cancelled() || caller.is_cancelled() || lifetime.is_cancelled() {
        Some(SubagentError::Cancelled)
    } else {
        None
    }
}

fn oldest_idle(shared: &Shared) -> Option<String> {
    let state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut best: Option<(String, String)> = None;
    for id in state.records.keys() {
        if !is_idle_unload_candidate(&state, id) {
            continue;
        }
        let created = state
            .records
            .get(id)
            .map(|record| record.created_at.clone())
            .unwrap_or_default();
        let key = (created, id.clone());
        let replace = match &best {
            None => true,
            Some(current) => key.0 < current.0 || (key.0 == current.0 && key.1 < current.1),
        };
        if replace {
            best = Some(key);
        }
    }
    best.map(|(_, id)| id)
}

fn is_idle_unload_candidate(state: &ManagerState, id: &str) -> bool {
    let Some(record) = state.records.get(id) else {
        return false;
    };
    if !record.resident || state.stopping.contains(id) {
        return false;
    }
    let Some(runtime) = state.runtimes.get(id) else {
        return false;
    };
    if runtime.handle.is_none() && runtime.stop_failed.is_none() {
        return false;
    }
    if runtime.view.admission.running_prompt_id().is_some() || runtime.view.admission.any_queued() {
        return false;
    }
    matches!(
        record.snapshot.status,
        SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Cancelled
    )
}

/// `Ok(true)` means a slot was freed. `Ok(false)` means the candidate was no longer idle.
async fn unload_if_still_idle(
    shared: &Arc<Shared>,
    id: &str,
    call: &CancellationToken,
    caller: &CancellationToken,
) -> Result<bool, SubagentError> {
    let mutex = agent_mutex(shared, id);
    let guard = tokio::select! {
        biased;
        _ = call.cancelled() => return Err(SubagentError::Cancelled),
        _ = caller.cancelled() => return Err(SubagentError::Cancelled),
        _ = shared.lifetime.cancelled() => return Err(SubagentError::Cancelled),
        guard = mutex.lock_owned() => guard,
    };
    let still_idle = {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        is_idle_unload_candidate(&state, id)
    };
    if !still_idle {
        drop(guard);
        return Ok(false);
    }
    let (_stopped, ticket) = begin_stop(shared, id.to_string()).await;
    let outcome = wait_stop_budget(ticket, call, caller, &shared.lifetime).await;
    drop(guard);
    match outcome {
        StopBudget::Ready(Ok(())) => {
            untrack(shared, id);
            Ok(true)
        }
        StopBudget::Ready(Err(message)) => Err(SubagentError::Runtime(format!("{id} {message}"))),
        StopBudget::TimedOut(rx) => {
            spawn_late_untrack(Arc::clone(shared), id.to_string(), rx);
            Err(SubagentError::Runtime(format!("{id} unload timed out")))
        }
        StopBudget::Cancelled(rx) => {
            spawn_late_untrack(Arc::clone(shared), id.to_string(), rx);
            Err(SubagentError::Cancelled)
        }
    }
}

enum StopBudget {
    Ready(Result<(), String>),
    TimedOut(watch::Receiver<Option<Result<(), String>>>),
    Cancelled(watch::Receiver<Option<Result<(), String>>>),
}

async fn wait_stop_budget(
    ticket: StopWait,
    call: &CancellationToken,
    caller: &CancellationToken,
    lifetime: &CancellationToken,
) -> StopBudget {
    let mut rx = match ticket {
        StopWait::Ready(result) => return StopBudget::Ready(result),
        StopWait::Watch(rx) => rx,
    };
    let sleep = tokio::time::sleep(STOP_BUDGET);
    tokio::pin!(sleep);
    loop {
        if let Some(result) = rx.borrow().clone() {
            return StopBudget::Ready(result);
        }
        tokio::select! {
            biased;
            _ = call.cancelled() => return StopBudget::Cancelled(rx),
            _ = caller.cancelled() => return StopBudget::Cancelled(rx),
            _ = lifetime.cancelled() => return StopBudget::Cancelled(rx),
            _ = &mut sleep => {
                if let Some(result) = rx.borrow().clone() {
                    return StopBudget::Ready(result);
                }
                return StopBudget::TimedOut(rx);
            }
            changed = rx.changed() => {
                if changed.is_err() {
                    return StopBudget::Ready(Err(
                        "child stop ended before publishing a result".into(),
                    ));
                }
            }
        }
    }
}

fn spawn_late_untrack(
    shared: Arc<Shared>,
    id: String,
    mut rx: watch::Receiver<Option<Result<(), String>>>,
) {
    tokio::spawn(async move {
        loop {
            if let Some(result) = rx.borrow().clone() {
                if result.is_ok() {
                    untrack(&shared, &id);
                }
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    });
}

async fn dispatch_stop(shared: Arc<Shared>, kind: StopKind) -> Result<(), SubagentError> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = stop_batch(shared, kind).await;
        let _ = tx.send(result);
    });
    match rx.await {
        Ok(result) => result,
        Err(_) => Err(SubagentError::Cancelled),
    }
}

async fn stop_batch(shared: Arc<Shared>, kind: StopKind) -> Result<(), SubagentError> {
    let owner = claim_stop_admission(&shared, kind);
    bump_generation(&shared);
    if matches!(kind, StopKind::Shutdown) {
        shared.lifetime.cancel();
    }
    let ids: Vec<String> = {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.runtimes.keys().cloned().collect()
    };
    let mut tickets = Vec::with_capacity(ids.len());
    for id in ids {
        tickets.push(begin_stop(&shared, id).await);
    }
    let started = Instant::now();
    let mut errors = Vec::new();
    for (id, ticket) in tickets {
        let remaining = STOP_BUDGET.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            match poll_stop_receipt(&ticket) {
                Some(Ok(())) => untrack(&shared, &id),
                Some(Err(message)) => errors.push(format!("{id} {message}")),
                None => errors.push(id),
            }
            continue;
        }
        match tokio::time::timeout(remaining, wait_ticket(ticket)).await {
            Ok(Ok(())) => untrack(&shared, &id),
            Ok(Err(message)) => errors.push(format!("{id} {message}")),
            Err(_) => errors.push(id),
        }
    }
    if let Err(message) = wait_live_drained(&shared, started).await {
        errors.push(message);
    }
    if !errors.is_empty() {
        return Err(SubagentError::Runtime(errors.join(" ")));
    }
    if matches!(kind, StopKind::Close) {
        restore_owned_admission(&shared, owner);
    }
    if matches!(kind, StopKind::Shutdown) {
        sweep_unfinished_records(&shared);
    }
    Ok(())
}

fn sweep_unfinished_records(shared: &Shared) {
    let updated = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let live: BTreeSet<String> = state.runtimes.keys().cloned().collect();
        let mut updated = Vec::new();
        for record in state.records.values_mut() {
            if record.resident || live.contains(&record.snapshot.agent_id) {
                continue;
            }
            match record.snapshot.status {
                SubagentStatus::Pending | SubagentStatus::Running => {
                    record.snapshot.status = SubagentStatus::Interrupted;
                    record.reloadable = false;
                    record.snapshot.reloadable = false;
                    record.snapshot.resident = false;
                    record.resident = false;
                    record.updated_at = utc_now();
                    updated.push(record.clone());
                }
                _ => {}
            }
        }
        updated
    };
    for record in updated {
        let _ = shared.store.write_record(&record);
    }
}

fn emit_subagent_updated(shared: &Shared, agent_id: &str) {
    let snapshot = {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = state.records.get(agent_id) else {
            return;
        };
        let mut snapshot = record.snapshot.clone();
        if let Some(resident) = state.runtimes.get(agent_id) {
            overlay_live(&mut snapshot, &resident.view);
        }
        snapshot
    };
    let _ = shared
        .parent
        .events
        .send(SessionEvent::SubagentUpdated { snapshot });
}

async fn begin_stop(shared: &Arc<Shared>, id: String) -> (String, StopWait) {
    let _lock = shared.stop_lock.lock().await;
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(resident) = state.runtimes.get_mut(&id) else {
        return (id, StopWait::Ready(Ok(())));
    };
    // An Ok already in the watch outranks a cached failure. A stored Err, or
    // a watch that is still empty, keeps the resident. A second Err does not
    // free the slot.
    if let Some(rx) = resident.stop_rx.clone() {
        let published = rx.borrow().clone();
        if let Some(Ok(())) = published {
            return (id, StopWait::Ready(Ok(())));
        }
        if let Some(message) = resident.stop_failed.clone() {
            return (id, StopWait::Ready(Err(message)));
        }
        return (id, StopWait::Watch(rx));
    }
    if let Some(message) = resident.stop_failed.clone() {
        return (id, StopWait::Ready(Err(message)));
    }
    let Some(handle) = resident.handle.take() else {
        return (
            id.clone(),
            StopWait::Ready(Err(format!("child handle missing for {id}"))),
        );
    };
    // Leave the event supervisor running so a turn that already finished can
    // still record Completed or Failed. Aborting it here made untrack treat
    // that agent as a crash.
    let events_task = resident.events.take();
    let events_stop = resident.events_stop.clone();
    let (tx, rx) = watch::channel(None::<Result<(), String>>);
    resident.stop_rx = Some(rx.clone());
    state.stopping.insert(id.clone());
    drop(state);
    drop(_lock);
    let shared_for_task = Arc::clone(shared);
    let id_for_task = id.clone();
    tokio::spawn(async move {
        let result = handle.shutdown().await;
        if let Err(message) = result {
            restore_after_stop_failure(
                &shared_for_task,
                &id_for_task,
                handle,
                events_task,
                message.clone(),
            );
            let _ = tx.send(Some(Err(message)));
            return;
        }
        drop(handle);
        events_stop.cancel();
        if let Some(task) = events_task {
            let _ = task.await;
        }
        let _ = tx.send(Some(Ok(())));
    });
    (id, StopWait::Watch(rx))
}

fn restore_after_stop_failure(
    shared: &Shared,
    id: &str,
    handle: SessionHandle,
    events: Option<JoinHandle<()>>,
    message: String,
) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(resident) = state.runtimes.get_mut(id) {
        resident.handle = Some(handle);
        if resident.events.is_none() {
            resident.events = events;
        } else if let Some(task) = events {
            task.abort();
        }
        resident.stop_failed = Some(format!("{id} {message}"));
    } else if let Some(task) = events {
        task.abort();
    }
    state.stopping.remove(id);
}

fn poll_stop_receipt(ticket: &StopWait) -> Option<Result<(), String>> {
    match ticket {
        StopWait::Ready(result) => Some(result.clone()),
        StopWait::Watch(rx) => rx.borrow().clone(),
    }
}

async fn wait_ticket(ticket: StopWait) -> Result<(), String> {
    match ticket {
        StopWait::Ready(result) => result,
        StopWait::Watch(mut rx) => loop {
            if let Some(result) = rx.borrow().clone() {
                return result;
            }
            if rx.changed().await.is_err() {
                return Err("child stop ended before publishing a result".into());
            }
        },
    }
}

fn untrack(shared: &Shared, id: &str) {
    let record = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.stopping.remove(id);
        let Some(mut record) = state.records.get(id).cloned() else {
            state.runtimes.remove(id);
            return;
        };
        if !record.resident {
            state.runtimes.remove(id);
            return;
        }
        record.resident = false;
        record.snapshot.resident = false;
        if matches!(
            record.snapshot.status,
            SubagentStatus::Pending | SubagentStatus::Running
        ) {
            if let Some(live) = state.runtimes.get(id).and_then(|resident| {
                *resident
                    .view
                    .live_status
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            }) {
                if matches!(
                    live,
                    SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Cancelled
                ) {
                    record.snapshot.status = live;
                }
            }
        }
        match record.snapshot.status {
            SubagentStatus::Pending | SubagentStatus::Running => {
                record.snapshot.status = SubagentStatus::Interrupted;
                record.snapshot.follow_up = None;
                record.reloadable = false;
                record.snapshot.reloadable = false;
            }
            SubagentStatus::Cancelled => {
                record.reloadable = false;
                record.snapshot.reloadable = false;
            }
            _ => {}
        }
        if status_is_terminal(record.snapshot.status) {
            record.snapshot.follow_up = None;
        }
        record.updated_at = utc_now();
        state.resident = state.resident.saturating_sub(1);
        state.runtimes.remove(id);
        state.records.insert(id.to_string(), record.clone());
        record
    };
    let _ = shared.store.write_record(&record);
    emit_subagent_updated(shared, id);
}

pub use v2::{AgentInboxDrainerSlot, AgentTreeManager, AgentTreeManagerConfig, PendingSpawnGuard};

#[allow(dead_code)]
mod v2 {
    use std::any::Any;
    use std::collections::{HashMap, HashSet};
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, Weak};
    use std::time::Duration;

    use agent::RoleCatalog;
    use async_trait::async_trait;
    use protocol::{
        AgentMessageDraft, AgentMessageKind, AgentTurnStatus, ConversationItem, ThinkingLevel,
    };
    use tokio::sync::{oneshot, Notify, OwnedRwLockReadGuard};
    use tokio::task::{JoinHandle, JoinSet};
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::task_tracker::TaskTrackerToken;
    use tokio_util::task::TaskTracker;
    use tools::{
        task_dir_for, AgentControl, AgentInterruptResult, AgentListResult, AgentMessageMode,
        AgentPath, AgentSendResult, AgentSnapshotV2, AgentSpawnResult, AgentStatus,
        AgentWaitResult, ForkTurns, KillOutcome, PathError, SessionPolicy, SubagentError,
        TaskLogConfig, TaskLogPage, TaskLogStore, TaskPhase, TaskRecordSnapshot,
        TreeCleanupReport, WaitBounds, MAX_DISPLAY_BYTES,
    };

    use super::super::boot::SubagentBootV2;
    use super::super::config::{
        ChildConfigResolver, ReloadConfigError, DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };
    use super::super::control_slot::AgentControlSlot;
    use super::super::control_view::{self, AgentControlView};
    use super::super::factory::{
        remove_staged_artifacts_sync, ChildSessionFactory, SpawnPause, SpawnTestGate,
        StagedChildArtifacts, V2ReloadRequest, V2SpawnRequest,
    };
    use super::super::fork;
    use super::super::inbox::{ActivityEvent, DeliveryTiming};
    use super::super::store::{AgentRecordV2, SubagentStore, AGENT_RECORD_V2_VERSION};
    use super::super::taint::{
        CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, ProvisionalTaintGuard,
        SessionCheckpointTaint, TurnEffectKind,
    };
    use super::super::tree::{
        agent_status_from_turn_outcome, AdmissionMode, CachedOpResult, ExecutionPermit,
        FenceBarrierGuard, IdempotencyKey, OpAdmission, OpFingerprint, OpGuard, PathEntry,
        PathReservationGuard, ResidencySlotGuard, ResidentRuntime, TerminalDisposition,
        TreeAdmissionFence, TreeNode, TreeState,
    };
    use super::{cap_notice, read_transcript_file, transcript_unavailable, utc_now, WaitTestHooks, MAX_MESSAGE_BYTES};
    use crate::session::rewind_state::RewindAdmission;
    use crate::session::{
        AgentInboxDrainer, NextAgentTurn, SessionCommand, SessionEvent, SessionEventReceiver,
        SessionHandle, SessionRef, TurnOutcome, SHUTDOWN_TURN_ERROR,
    };

    const ACCEPT_RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);
    const CANCELLED_EVENT_FLUSH_WAIT: Duration = Duration::from_millis(50);

    #[derive(Clone, Default)]
    pub struct AgentInboxDrainerSlot {
        inner: Arc<Mutex<Option<Arc<dyn AgentInboxDrainer>>>>,
    }

    impl AgentInboxDrainerSlot {
        pub fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        pub fn bind(&self, drainer: Arc<dyn AgentInboxDrainer>) {
            *self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(drainer);
        }

        fn bound(&self) -> Option<Arc<dyn AgentInboxDrainer>> {
            self.inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl AgentInboxDrainer for AgentInboxDrainerSlot {
        async fn drain_ready(
            &self,
            for_running_turn: bool,
            close_if_empty: bool,
            turn_id: &str,
        ) -> Result<usize, String> {
            match self.bound() {
                Some(drainer) => {
                    drainer
                        .drain_ready(for_running_turn, close_if_empty, turn_id)
                        .await
                }
                None => Ok(0),
            }
        }

        fn on_sampling_submitted(&self, message_ids: &[String]) {
            if let Some(drainer) = self.bound() {
                drainer.on_sampling_submitted(message_ids);
            }
        }

        fn on_turn_finished_and_claim_next(
            &self,
            finished_turn_id: &str,
            outcome: &TurnOutcome,
            allow_chain: bool,
        ) -> Option<NextAgentTurn> {
            self.bound().and_then(|drainer| {
                drainer.on_turn_finished_and_claim_next(finished_turn_id, outcome, allow_chain)
            })
        }
    }

    #[derive(Clone, Debug)]
    pub struct AgentTreeManagerConfig {
        pub role_catalog: RoleCatalog,
        pub default_thinking_level: ThinkingLevel,
        pub max_resident_subagents: usize,
        pub wait_bounds: WaitBounds,
    }

    impl Default for AgentTreeManagerConfig {
        fn default() -> Self {
            Self {
                role_catalog: RoleCatalog::builtin(),
                default_thinking_level: ThinkingLevel::Medium,
                max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
                wait_bounds: WaitBounds::default(),
            }
        }
    }

    struct LiveHandle {
        runtime_gen: u64,
        session_ref: SessionRef,
        handle: Option<SessionHandle>,
        drain_lock: Arc<tokio::sync::Mutex<()>>,
        caller_taint: Option<Arc<CallerTaintSession>>,
        partial_text: Arc<Mutex<String>>,
        event_stop: CancellationToken,
        event_done: Arc<Notify>,
        event_task: Option<JoinHandle<()>>,
    }

    struct PendingInitialTurn {
        runtime_gen: u64,
        turn_id: String,
        early_terminal: Option<(TurnOutcome, bool)>,
    }

    type ChildControlFactory = Arc<dyn Fn(&str) -> Arc<dyn AgentControl> + Send + Sync>;

    struct SharedTree {
        root_session_id: String,
        root_ref: SessionRef,
        tree: Arc<Mutex<TreeState>>,
        fence: Arc<TreeAdmissionFence>,
        shutdown_cancel: CancellationToken,
        terminal_tasks: TaskTracker,
        turn_settled: Arc<Notify>,
        store: SubagentStore,
        factory: ChildSessionFactory,
        config_resolver: Arc<dyn ChildConfigResolver>,
        role_catalog: RoleCatalog,
        default_thinking_level: ThinkingLevel,
        wait_bounds: WaitBounds,
        taint_coordinator: CallerTaintCoordinator,
        live_handles: Mutex<HashMap<String, LiveHandle>>,
        pending_initial_turns: Mutex<HashMap<String, PendingInitialTurn>>,
        live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
        child_control_factory: Mutex<Option<ChildControlFactory>>,
        test_gate: Mutex<Option<SpawnTestGate>>,
        drain_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        pending_check_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        rollback_taint_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        interrupt_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        inject_note_drain_error: Mutex<Option<String>>,
        wait_hooks: Mutex<WaitTestHooks>,
    }

    #[derive(Clone)]
    pub struct AgentTreeManager {
        shared: Arc<SharedTree>,
    }

    /// RAII guard for uncommitted child spawns; dropping without `disarm()` detaches a
    /// `TaskTrackerToken`-held task to shut down any provisional actor, delete staged disk
    /// artifacts, roll back provisional taint, and release reservations.
    pub struct PendingSpawnGuard {
        fence_token: Option<TaskTrackerToken>,
        shared: Weak<SharedTree>,
        op_guard: Option<OpGuard>,
        path_guard: Option<PathReservationGuard>,
        slot_guard: Option<ResidencySlotGuard>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        child_handle_slot: Arc<Mutex<Option<SessionHandle>>>,
        staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
        owned_handle: Option<SessionHandle>,
        inserted_node_sid: Option<String>,
        disarmed: bool,
    }

    impl PendingSpawnGuard {
        #[allow(clippy::too_many_arguments)]
        fn new(
            fence_token: TaskTrackerToken,
            shared: &Arc<SharedTree>,
            op_guard: OpGuard,
            path_guard: PathReservationGuard,
            slot_guard: ResidencySlotGuard,
            exec_permit: Arc<ExecutionPermit>,
            taint_guard: ProvisionalTaintGuard,
            child_handle_slot: Arc<Mutex<Option<SessionHandle>>>,
            staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
        ) -> Self {
            Self {
                fence_token: Some(fence_token),
                shared: Arc::downgrade(shared),
                op_guard: Some(op_guard),
                path_guard: Some(path_guard),
                slot_guard: Some(slot_guard),
                exec_permit: Some(exec_permit),
                taint_guard: Some(taint_guard),
                child_handle_slot,
                staged_slot,
                owned_handle: None,
                inserted_node_sid: None,
                disarmed: false,
            }
        }

        fn take_parts(&mut self) -> PendingSpawnCleanup {
            PendingSpawnCleanup {
                fence_token: self.fence_token.take(),
                shared: self.shared.upgrade(),
                op_guard: self.op_guard.take(),
                path_guard: self.path_guard.take(),
                slot_guard: self.slot_guard.take(),
                exec_permit: self.exec_permit.take(),
                taint_guard: self.taint_guard.take(),
                child_handle_slot: Arc::clone(&self.child_handle_slot),
                staged_slot: Arc::clone(&self.staged_slot),
                owned_handle: self.owned_handle.take(),
                inserted_node_sid: self.inserted_node_sid.take(),
            }
        }

        async fn rollback_now(mut self, err: SubagentError) {
            self.disarmed = true;
            self.take_parts().run(err).await;
        }

        fn disarm(&mut self) {
            self.disarmed = true;
            self.fence_token = None;
            self.exec_permit = None;
        }
    }

    impl Drop for PendingSpawnGuard {
        fn drop(&mut self) {
            if self.disarmed {
                return;
            }
            self.disarmed = true;
            let parts = self.take_parts();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    parts.run(SubagentError::Cancelled).await;
                });
            }
        }
    }

    struct PendingSpawnCleanup {
        fence_token: Option<TaskTrackerToken>,
        shared: Option<Arc<SharedTree>>,
        op_guard: Option<OpGuard>,
        path_guard: Option<PathReservationGuard>,
        slot_guard: Option<ResidencySlotGuard>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        child_handle_slot: Arc<Mutex<Option<SessionHandle>>>,
        staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
        owned_handle: Option<SessionHandle>,
        inserted_node_sid: Option<String>,
    }

    impl PendingSpawnCleanup {
        async fn run(mut self, err: SubagentError) {
            let _token = self.fence_token.take();
            if let Some(ref shared) = self.shared {
                if let Some(ref sid) = self.inserted_node_sid {
                    shared
                        .pending_initial_turns
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(sid);
                    if let Some(live) = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(sid)
                    {
                        live.event_stop.cancel();
                        if let Some(task) = live.event_task {
                            task.abort();
                        }
                        if self.owned_handle.is_none() {
                            self.owned_handle = live.handle;
                        }
                    }
                }
            }

            let handle = self.owned_handle.take().or_else(|| {
                self.child_handle_slot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
            });
            if let Some(handle) = handle {
                let _ = handle.shutdown().await;
            }

            let artifacts = self
                .staged_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(ref shared) = self.shared {
                if let Some(ref artifacts) = artifacts {
                    let _ = shared.store.remove_record(&artifacts.session_id);
                    remove_staged_artifacts_sync(&artifacts.session_path, &artifacts.images_dir);
                }
                let sid_to_remove = self
                    .inserted_node_sid
                    .take()
                    .or_else(|| artifacts.as_ref().map(|a| a.session_id.clone()));
                if let Some(sid) = sid_to_remove {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.nodes_by_session.remove(&sid);
                    state.runtimes_by_session.remove(&sid);
                }
            } else if let Some(ref artifacts) = artifacts {
                remove_staged_artifacts_sync(&artifacts.session_path, &artifacts.images_dir);
            }

            if let Some(taint) = self.taint_guard.take() {
                let _ = taint.rollback_pre_accept().await;
            }

            drop(self.exec_permit.take());
            drop(self.slot_guard.take());
            drop(self.path_guard.take());
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.rollback(err);
            }
        }
    }

    enum AcceptRxState {
        NotSent,
        Pending(oneshot::Receiver<Result<String, String>>),
        ConsumedAccepted,
        ConsumedRejected {
            err: SubagentError,
            actor_closed: bool,
        },
        CheckPendingOnly,
    }

    #[derive(Clone)]
    enum AcceptProbeVerdict {
        Accepted,
        Rejected {
            err: SubagentError,
            actor_closed: bool,
        },
        CheckPendingOnly,
    }

    fn probe_pending_accept_rx(
        mut rx: oneshot::Receiver<Result<String, String>>,
        close_means_dead: bool,
    ) -> (AcceptRxState, AcceptProbeVerdict) {
        // Probe BEFORE rx.close() to distinguish an already-dropped sender (dead actor)
        // from a live sender that simply hasn't answered yet (close() forces Empty -> Closed).
        let before_close = rx.try_recv();
        let was_closed_before_close =
            matches!(before_close, Err(oneshot::error::TryRecvError::Closed));
        rx.close();
        let after_close = match before_close {
            Ok(val) => Ok(val),
            Err(_) => rx.try_recv(),
        };
        match after_close {
            Ok(Ok(_)) => (AcceptRxState::ConsumedAccepted, AcceptProbeVerdict::Accepted),
            Ok(Err(msg)) => {
                let actor_closed = close_means_dead
                    && (msg.contains("session actor closed") || msg.contains("shut down"));
                let err = SubagentError::Runtime(msg);
                (
                    AcceptRxState::ConsumedRejected {
                        err: err.clone(),
                        actor_closed,
                    },
                    AcceptProbeVerdict::Rejected { err, actor_closed },
                )
            }
            Err(_) if was_closed_before_close => {
                let err = SubagentError::Runtime("session actor closed".into());
                (
                    AcceptRxState::ConsumedRejected {
                        err: err.clone(),
                        actor_closed: close_means_dead,
                    },
                    AcceptProbeVerdict::Rejected {
                        err,
                        actor_closed: close_means_dead,
                    },
                )
            }
            Err(_) => (
                AcceptRxState::CheckPendingOnly,
                AcceptProbeVerdict::CheckPendingOnly,
            ),
        }
    }

    enum SendPhase {
        PreAcceptWakeIdle {
            target_sid: String,
            runtime_gen: u64,
            turn_id: String,
            prev_status: AgentStatus,
            inbox_seq: u64,
            message_id: String,
            sender_path: String,
            mode: AgentMessageMode,
            accept_state: AcceptRxState,
        },
        PreAcceptIdleNote {
            target_sid: String,
            resident_gen: Option<u64>,
            is_target_root: bool,
            inbox_seq: u64,
            message_id: String,
            sender_path: String,
            accept_state: AcceptRxState,
        },
        AcceptedBeforeCommit {
            target_sid: String,
            message_id: String,
            sender_path: String,
            inbox_seq: u64,
            kind: AgentMessageKind,
            turn_id: Option<String>,
            summary: &'static str,
            activity_recorded: bool,
            result: AgentSendResult,
        },
    }

    /// RAII guard for send operations past reservation/mutation; dropping without `disarm()` or
    /// `commit_now()`/`rollback_now()` detaches a `TaskTrackerToken`-held task to settle
    /// `in_flight_delivery_count`, `NodeInbox`, `NodeActivityLog`, taint, and `ops_table`.
    struct PendingSendGuard {
        fence_token: Option<TaskTrackerToken>,
        shared: Weak<SharedTree>,
        op_guard: Option<OpGuard>,
        pin: Option<OwnedRwLockReadGuard<()>>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        phase: Option<SendPhase>,
        disarmed: bool,
    }

    impl PendingSendGuard {
        fn new(
            fence_token: TaskTrackerToken,
            shared: &Arc<SharedTree>,
            op_guard: OpGuard,
            pin: Option<OwnedRwLockReadGuard<()>>,
            exec_permit: Option<Arc<ExecutionPermit>>,
            taint_guard: ProvisionalTaintGuard,
            phase: SendPhase,
        ) -> Self {
            Self {
                fence_token: Some(fence_token),
                shared: Arc::downgrade(shared),
                op_guard: Some(op_guard),
                pin,
                exec_permit,
                taint_guard: Some(taint_guard),
                phase: Some(phase),
                disarmed: false,
            }
        }

        fn set_accept_rx(&mut self, rx: oneshot::Receiver<Result<String, String>>) {
            self.set_accept_state(AcceptRxState::Pending(rx));
        }

        fn set_accept_state(&mut self, next: AcceptRxState) {
            match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle { accept_state, .. })
                | Some(SendPhase::PreAcceptIdleNote { accept_state, .. }) => {
                    *accept_state = next;
                }
                _ => {}
            }
        }

        fn accept_rx_mut(&mut self) -> Option<&mut oneshot::Receiver<Result<String, String>>> {
            match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle {
                    accept_state: AcceptRxState::Pending(rx),
                    ..
                })
                | Some(SendPhase::PreAcceptIdleNote {
                    accept_state: AcceptRxState::Pending(rx),
                    ..
                }) => Some(rx),
                _ => None,
            }
        }

        fn probe_and_mark_accept(&mut self, close_means_dead: bool) -> AcceptProbeVerdict {
            let slot = match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle { accept_state, .. })
                | Some(SendPhase::PreAcceptIdleNote { accept_state, .. }) => accept_state,
                _ => return AcceptProbeVerdict::CheckPendingOnly,
            };
            match std::mem::replace(slot, AcceptRxState::CheckPendingOnly) {
                AcceptRxState::Pending(rx) => {
                    let (next_state, verdict) = probe_pending_accept_rx(rx, close_means_dead);
                    *slot = next_state;
                    verdict
                }
                AcceptRxState::ConsumedAccepted => {
                    *slot = AcceptRxState::ConsumedAccepted;
                    AcceptProbeVerdict::Accepted
                }
                AcceptRxState::ConsumedRejected { err, actor_closed } => {
                    *slot = AcceptRxState::ConsumedRejected {
                        err: err.clone(),
                        actor_closed,
                    };
                    AcceptProbeVerdict::Rejected { err, actor_closed }
                }
                AcceptRxState::NotSent => {
                    *slot = AcceptRxState::NotSent;
                    AcceptProbeVerdict::CheckPendingOnly
                }
                AcceptRxState::CheckPendingOnly => AcceptProbeVerdict::CheckPendingOnly,
            }
        }

        fn set_accepted_before_commit(
            &mut self,
            activity_recorded: bool,
            result: AgentSendResult,
        ) {
            let phase = self.phase.take();
            match phase {
                Some(SendPhase::PreAcceptWakeIdle {
                    target_sid,
                    turn_id,
                    inbox_seq,
                    message_id,
                    sender_path,
                    mode,
                    ..
                }) => {
                    self.phase = Some(SendPhase::AcceptedBeforeCommit {
                        target_sid,
                        message_id,
                        sender_path,
                        inbox_seq,
                        kind: AgentMessageKind::Followup,
                        turn_id: Some(turn_id),
                        summary: if mode == AgentMessageMode::Steer {
                            "steer followup"
                        } else {
                            "queued followup"
                        },
                        activity_recorded,
                        result,
                    });
                }
                Some(SendPhase::PreAcceptIdleNote {
                    target_sid,
                    inbox_seq,
                    message_id,
                    sender_path,
                    ..
                }) => {
                    self.phase = Some(SendPhase::AcceptedBeforeCommit {
                        target_sid,
                        message_id,
                        sender_path,
                        inbox_seq,
                        kind: AgentMessageKind::Message,
                        turn_id: None,
                        summary: "note received",
                        activity_recorded,
                        result,
                    });
                }
                other => {
                    self.phase = other;
                }
            }
        }

        fn take_parts(&mut self) -> PendingSendCleanup {
            PendingSendCleanup {
                fence_token: self.fence_token.take(),
                shared: self.shared.upgrade(),
                op_guard: self.op_guard.take(),
                pin: self.pin.take(),
                exec_permit: self.exec_permit.take(),
                taint_guard: self.taint_guard.take(),
                phase: self.phase.take(),
            }
        }

        async fn commit_now(mut self) -> AgentSendResult {
            if let Some(taint) = self.taint_guard.take() {
                let _ = taint.finalize().await;
            }
            let result = match self.phase.take() {
                Some(SendPhase::AcceptedBeforeCommit {
                    target_sid,
                    message_id,
                    sender_path,
                    inbox_seq,
                    kind,
                    turn_id,
                    summary,
                    activity_recorded,
                    result,
                }) => {
                    if !activity_recorded {
                        if let Some(shared) = self.shared.upgrade() {
                            record_accepted_send_activity(
                                &shared,
                                &target_sid,
                                inbox_seq,
                                &message_id,
                                &sender_path,
                                kind,
                                turn_id,
                                summary,
                            );
                        }
                    }
                    result
                }
                _ => unreachable!("commit_now requires AcceptedBeforeCommit phase"),
            };
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.commit(CachedOpResult::Send(result.clone()));
            }
            self.disarm();
            result
        }

        async fn rollback_now(mut self, err: SubagentError, purge_dead: bool) {
            self.disarmed = true;
            self.take_parts().finish_rejected(err, purge_dead).await;
        }

        fn disarm(&mut self) {
            self.disarmed = true;
            self.fence_token = None;
            self.exec_permit = None;
            self.pin = None;
        }
    }

    impl Drop for PendingSendGuard {
        fn drop(&mut self) {
            if self.disarmed {
                return;
            }
            self.disarmed = true;
            match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle { accept_state, .. })
                    if matches!(accept_state, AcceptRxState::Pending(_)) =>
                {
                    if let AcceptRxState::Pending(rx) =
                        std::mem::replace(accept_state, AcceptRxState::CheckPendingOnly)
                    {
                        let (next_state, _) = probe_pending_accept_rx(rx, true);
                        *accept_state = next_state;
                    }
                }
                Some(SendPhase::PreAcceptIdleNote {
                    is_target_root,
                    accept_state,
                    ..
                }) if matches!(accept_state, AcceptRxState::Pending(_)) => {
                    let close_means_dead = !*is_target_root;
                    if let AcceptRxState::Pending(rx) =
                        std::mem::replace(accept_state, AcceptRxState::CheckPendingOnly)
                    {
                        let (next_state, _) = probe_pending_accept_rx(rx, close_means_dead);
                        *accept_state = next_state;
                    }
                }
                _ => {}
            }
            let parts = self.take_parts();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    parts.finish_on_drop().await;
                });
            }
        }
    }

    struct PendingSendCleanup {
        fence_token: Option<TaskTrackerToken>,
        shared: Option<Arc<SharedTree>>,
        op_guard: Option<OpGuard>,
        pin: Option<OwnedRwLockReadGuard<()>>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        phase: Option<SendPhase>,
    }

    impl PendingSendCleanup {
        async fn finish_rejected(mut self, err: SubagentError, purge_dead: bool) {
            let _token = self.fence_token.take();
            if let Some(ref shared) = self.shared {
                match self.phase.take() {
                    Some(SendPhase::PreAcceptWakeIdle {
                        target_sid,
                        runtime_gen,
                        turn_id,
                        prev_status,
                        inbox_seq,
                        message_id,
                        ..
                    }) => {
                        let next_turn = rollback_or_handoff_idle_send(
                            shared,
                            &target_sid,
                            runtime_gen,
                            &turn_id,
                            prev_status,
                            inbox_seq,
                            &message_id,
                            !purge_dead,
                        );
                        let pin = self.pin.take();
                        drop(self.exec_permit.take());
                        if purge_dead {
                            drop(pin);
                            purge_dead_child_runtime(shared, &target_sid, runtime_gen);
                        } else if let Some(next_turn) = next_turn {
                            // Spawn `dispatch_handoff_wake` synchronously BEFORE any `.await`
                            // (e.g. `taint.rollback_pre_accept().await`) so dropping the caller
                            // Future mid-rollback can never strand `next_turn` in `Running`.
                            match (_token.clone(), tokio::runtime::Handle::try_current()) {
                                (Some(tok), Ok(rt)) => {
                                    let shared_wake = Arc::clone(shared);
                                    rt.spawn(async move {
                                        let _fence = tok;
                                        dispatch_handoff_wake(
                                            shared_wake,
                                            pin,
                                            target_sid,
                                            runtime_gen,
                                            prev_status,
                                            next_turn,
                                        )
                                        .await;
                                    });
                                }
                                _ => {
                                    drop(pin);
                                    let mut state =
                                        shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                                    state.rollback_unstarted_turn(
                                        &target_sid,
                                        runtime_gen,
                                        &next_turn.turn_id,
                                        prev_status,
                                    );
                                }
                            }
                        } else {
                            drop(pin);
                        }
                    }
                    Some(SendPhase::PreAcceptIdleNote {
                        target_sid,
                        resident_gen,
                        is_target_root,
                        inbox_seq,
                        message_id,
                        ..
                    }) => {
                        rollback_uncommitted_idle_note(shared, &target_sid, inbox_seq, &message_id);
                        drop(self.pin.take());
                        if purge_dead && !is_target_root {
                            if let Some(gen) = resident_gen {
                                purge_dead_child_runtime(shared, &target_sid, gen);
                            }
                        }
                    }
                    _ => {
                        drop(self.pin.take());
                        drop(self.exec_permit.take());
                    }
                }
            } else {
                drop(self.pin.take());
                drop(self.exec_permit.take());
            }
            if let Some(taint) = self.taint_guard.take() {
                #[cfg(test)]
                if let Some(ref shared) = self.shared {
                    park_optional_gate(&shared.rollback_taint_gate).await;
                }
                let _ = taint.rollback_pre_accept().await;
            }
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.rollback(err);
            }
        }

        async fn finish_accepted(
            mut self,
            target_sid: &str,
            inbox_seq: u64,
            message_id: &str,
            sender_path: &str,
            kind: AgentMessageKind,
            turn_id: Option<String>,
            summary: &'static str,
            activity_recorded: bool,
        ) {
            let _token = self.fence_token.take();
            if !activity_recorded {
                if let Some(ref shared) = self.shared {
                    record_accepted_send_activity(
                        shared,
                        target_sid,
                        inbox_seq,
                        message_id,
                        sender_path,
                        kind,
                        turn_id,
                        summary,
                    );
                }
            }
            if let Some(taint) = self.taint_guard.take() {
                let _ = taint.finalize().await;
            }
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.commit(CachedOpResult::Send(AgentSendResult {
                    accepted: true,
                    message_id: message_id.to_string(),
                }));
            }
            drop(self.pin.take());
            drop(self.exec_permit.take());
        }

        #[allow(clippy::too_many_arguments)]
        async fn resolve_idle_note_pending(
            mut self,
            target_sid: String,
            resident_gen: Option<u64>,
            is_target_root: bool,
            inbox_seq: u64,
            message_id: String,
            sender_path: String,
            err_if_pending: SubagentError,
        ) {
            let delivered = if let Some(ref shared) = self.shared {
                !is_inbox_seq_still_pending(shared, &target_sid, resident_gen, inbox_seq).await
            } else {
                false
            };
            if delivered {
                self.finish_accepted(
                    &target_sid,
                    inbox_seq,
                    &message_id,
                    &sender_path,
                    AgentMessageKind::Message,
                    None,
                    "note received",
                    false,
                )
                .await;
            } else {
                self.phase = Some(SendPhase::PreAcceptIdleNote {
                    target_sid,
                    resident_gen,
                    is_target_root,
                    inbox_seq,
                    message_id,
                    sender_path,
                    accept_state: AcceptRxState::NotSent,
                });
                self.finish_rejected(err_if_pending, false).await;
            }
        }

        async fn finish_on_drop(mut self) {
            match self.phase.take() {
                Some(SendPhase::AcceptedBeforeCommit {
                    target_sid,
                    message_id,
                    sender_path,
                    inbox_seq,
                    kind,
                    turn_id,
                    summary,
                    activity_recorded,
                    ..
                }) => {
                    self.finish_accepted(
                        &target_sid,
                        inbox_seq,
                        &message_id,
                        &sender_path,
                        kind,
                        turn_id,
                        summary,
                        activity_recorded,
                    )
                    .await;
                }
                Some(SendPhase::PreAcceptWakeIdle {
                    target_sid,
                    runtime_gen,
                    turn_id,
                    prev_status,
                    inbox_seq,
                    message_id,
                    sender_path,
                    mode,
                    accept_state,
                }) => match accept_state {
                    AcceptRxState::ConsumedAccepted => {
                        let summary = if mode == AgentMessageMode::Steer {
                            "steer followup"
                        } else {
                            "queued followup"
                        };
                        self.finish_accepted(
                            &target_sid,
                            inbox_seq,
                            &message_id,
                            &sender_path,
                            AgentMessageKind::Followup,
                            Some(turn_id),
                            summary,
                            false,
                        )
                        .await;
                    }
                    AcceptRxState::ConsumedRejected { err, actor_closed } => {
                        self.phase = Some(SendPhase::PreAcceptWakeIdle {
                            target_sid,
                            runtime_gen,
                            turn_id,
                            prev_status,
                            inbox_seq,
                            message_id,
                            sender_path,
                            mode,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(err, actor_closed).await;
                    }
                    AcceptRxState::NotSent
                    | AcceptRxState::CheckPendingOnly
                    | AcceptRxState::Pending(_) => {
                        self.phase = Some(SendPhase::PreAcceptWakeIdle {
                            target_sid,
                            runtime_gen,
                            turn_id,
                            prev_status,
                            inbox_seq,
                            message_id,
                            sender_path,
                            mode,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(SubagentError::Cancelled, false).await;
                    }
                },
                Some(SendPhase::PreAcceptIdleNote {
                    target_sid,
                    resident_gen,
                    is_target_root,
                    inbox_seq,
                    message_id,
                    sender_path,
                    accept_state,
                }) => match accept_state {
                    AcceptRxState::ConsumedAccepted => {
                        self.finish_accepted(
                            &target_sid,
                            inbox_seq,
                            &message_id,
                            &sender_path,
                            AgentMessageKind::Message,
                            None,
                            "note received",
                            false,
                        )
                        .await;
                    }
                    AcceptRxState::ConsumedRejected {
                        err,
                        actor_closed: true,
                    } => {
                        self.phase = Some(SendPhase::PreAcceptIdleNote {
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(err, !is_target_root).await;
                    }
                    AcceptRxState::ConsumedRejected {
                        err,
                        actor_closed: false,
                    } => {
                        self.resolve_idle_note_pending(
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            err,
                        )
                        .await;
                    }
                    AcceptRxState::CheckPendingOnly | AcceptRxState::Pending(_) => {
                        self.resolve_idle_note_pending(
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            SubagentError::Cancelled,
                        )
                        .await;
                    }
                    AcceptRxState::NotSent => {
                        self.phase = Some(SendPhase::PreAcceptIdleNote {
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(SubagentError::Cancelled, false).await;
                    }
                },
                None => {
                    drop(self.pin.take());
                    drop(self.exec_permit.take());
                    if let Some(taint) = self.taint_guard.take() {
                        let _ = taint.rollback_pre_accept().await;
                    }
                    if let Some(op_guard) = self.op_guard.take() {
                        op_guard.rollback(SubagentError::Cancelled);
                    }
                }
            }
        }
    }

    struct NodeInboxDrainer {
        shared: Weak<SharedTree>,
        session_id: Option<String>,
        staged_slot: Option<Arc<Mutex<Option<StagedChildArtifacts>>>>,
        runtime_gen: u64,
    }

    impl NodeInboxDrainer {
        fn for_session(shared: &Arc<SharedTree>, session_id: String, runtime_gen: u64) -> Arc<Self> {
            Arc::new(Self {
                shared: Arc::downgrade(shared),
                session_id: Some(session_id),
                staged_slot: None,
                runtime_gen,
            })
        }

        fn for_staged(
            shared: &Arc<SharedTree>,
            staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
            runtime_gen: u64,
        ) -> Arc<Self> {
            Arc::new(Self {
                shared: Arc::downgrade(shared),
                session_id: None,
                staged_slot: Some(staged_slot),
                runtime_gen,
            })
        }

        fn resolve_session_id(&self) -> Option<String> {
            if let Some(ref sid) = self.session_id {
                return Some(sid.clone());
            }
            self.staged_slot
                .as_ref()
                .and_then(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone())
                .map(|a| a.session_id)
        }
    }

    #[async_trait]
    impl AgentInboxDrainer for NodeInboxDrainer {
        async fn drain_ready(
            &self,
            for_running_turn: bool,
            close_if_empty: bool,
            _turn_id: &str,
        ) -> Result<usize, String> {
            let Some(shared) = self.shared.upgrade() else {
                return Err("agent tree manager closed".into());
            };
            let Some(session_id) = self.resolve_session_id() else {
                return Err("staged child session id unavailable".into());
            };
            let (session_ref, drain_lock) = {
                let handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let Some(live) = handles.get(&session_id) else {
                    return Err("session runtime unavailable".into());
                };
                if live.runtime_gen != self.runtime_gen && session_id != shared.root_session_id {
                    return Err("stale session runtime".into());
                }
                (live.session_ref.clone(), Arc::clone(&live.drain_lock))
            };
            let _drain_guard = drain_lock.lock().await;
            park_optional_gate(&shared.drain_gate).await;

            #[cfg(test)]
            if !for_running_turn {
                if let Some(err) = shared
                    .inject_note_drain_error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                {
                    return Err(err);
                }
            }

            let envelopes = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(node) = state.nodes_by_session.get(&session_id) else {
                    return Err("agent node not found".into());
                };
                let pending = node.inbox.pending_for_drain(for_running_turn, close_if_empty);
                if pending.is_empty() {
                    return Ok(0);
                }
                if !for_running_turn {
                    state.touch_lru(&session_id);
                }
                pending
            };

            let mut committed_seqs = Vec::with_capacity(envelopes.len());
            for env in envelopes {
                match session_ref.append_agent_message(env.draft).await {
                    Ok(_) => committed_seqs.push(env.seq),
                    Err(err) => {
                        if !committed_seqs.is_empty() {
                            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                            if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                                node.inbox.commit_delivered(&committed_seqs);
                            }
                        }
                        return Err(err);
                    }
                }
            }

            let count = committed_seqs.len();
            {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                    node.inbox.commit_delivered(&committed_seqs);
                }
            }
            Ok(count)
        }

        fn on_sampling_submitted(&self, message_ids: &[String]) {
            if message_ids.is_empty() {
                return;
            }
            let Some(shared) = self.shared.upgrade() else {
                return;
            };
            let Some(session_id) = self.resolve_session_id() else {
                return;
            };
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                if node.in_flight_delivery_count > 0 {
                    for id in message_ids {
                        if !node.activity_log.has_message_id(id) {
                            node.sampled_before_push.insert(id.clone());
                        }
                    }
                }
                node.activity_log.mark_delivered_seen_for_messages(message_ids);
            }
        }

        fn on_turn_finished_and_claim_next(
            &self,
            finished_turn_id: &str,
            outcome: &TurnOutcome,
            allow_chain: bool,
        ) -> Option<NextAgentTurn> {
            let shared = self.shared.upgrade()?;
            let session_id = self.resolve_session_id()?;

            if session_id == shared.root_session_id {
                let shutting_down = shared.fence.is_permanently_closed();
                let root_status = match outcome {
                    TurnOutcome::Error { message }
                        if message == SHUTDOWN_TURN_ERROR && shutting_down =>
                    {
                        AgentStatus::Interrupted
                    }
                    other => agent_status_from_turn_outcome(other),
                };
                let (should_flush, root_pin) = {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(rt) = state.runtimes_by_session.get_mut(&session_id) {
                        rt.active_turn_id = None;
                    }
                    let has_pending = state
                        .nodes_by_session
                        .get_mut(&session_id)
                        .map(|node| {
                            node.status = root_status;
                            node.last_turn_id = Some(finished_turn_id.to_string());
                            node.inbox.has_any_pending()
                        })
                        .unwrap_or(false);
                    let open = state.admission_mode() == AdmissionMode::Open;
                    let pin = state
                        .runtimes_by_session
                        .get(&session_id)
                        .and_then(|rt| rt.try_pin_residency());
                    (!shutting_down && open && has_pending && pin.is_some(), pin)
                };
                if should_flush {
                    let shared_flush = Arc::clone(&shared);
                    shared.terminal_tasks.spawn(async move {
                        let _pin = root_pin;
                        let _ = shared_flush
                            .root_ref
                            .drain_agent_inbox(false, None, None, None)
                            .await;
                    });
                }
                return None;
            }

            let (partial_text, event_done) = {
                let handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(&session_id)
                    .filter(|live| live.runtime_gen == self.runtime_gen)
                    .map(|live| (Arc::clone(&live.partial_text), Arc::clone(&live.event_done)))
                    .unwrap_or_else(|| (Arc::new(Mutex::new(String::new())), Arc::new(Notify::new())))
            };

            let (next, stopping_or_closed) = {
                let mut pending_initial = shared
                    .pending_initial_turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = pending_initial.get_mut(&session_id) {
                    if entry.runtime_gen == self.runtime_gen && entry.turn_id == finished_turn_id {
                        entry.early_terminal = Some((outcome.clone(), allow_chain));
                        return None;
                    }
                }
                drop(pending_initial);

                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let next = state.finish_turn_and_claim_next(
                    &session_id,
                    finished_turn_id,
                    outcome,
                    allow_chain,
                );
                if next.is_none() {
                    if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                        node.resumable = node.session_path.is_some()
                            && node.status != AgentStatus::Shutdown
                            && node.reload_failure.is_none();
                    }
                }
                let stopping_or_closed = state.admission_mode() != AdmissionMode::Open
                    || shared.fence.is_closed()
                    || state
                        .runtimes_by_session
                        .get(&session_id)
                        .is_some_and(|rt| rt.stopping);
                (next, stopping_or_closed)
            };
            shared.turn_settled.notify_waiters();

            let shared_term = Arc::clone(&shared);
            let sid = session_id;
            let gen = self.runtime_gen;
            let turn_id = finished_turn_id.to_string();
            let outcome_owned = outcome.clone();
            shared.terminal_tasks.spawn(async move {
                if matches!(outcome_owned, TurnOutcome::Cancelled) {
                    let _ = tokio::time::timeout(
                        CANCELLED_EVENT_FLUSH_WAIT,
                        event_done.notified(),
                    )
                    .await;
                }
                let partial = partial_text
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                let (turn_status, raw_body) =
                    turn_status_and_body_from_outcome(&outcome_owned, &partial, stopping_or_closed);
                route_turn_terminal_shared(
                    &shared_term,
                    &sid,
                    gen,
                    &turn_id,
                    turn_status,
                    raw_body,
                    false,
                )
                .await;
            });

            next
        }
    }

    impl AgentTreeManager {
        pub fn new(
            root: &SessionHandle,
            factory: ChildSessionFactory,
            boot: SubagentBootV2,
            config_resolver: Arc<dyn ChildConfigResolver>,
            config: AgentTreeManagerConfig,
        ) -> Self {
            let root_ref = root.session_ref();
            let root_session_id = root_ref.session_id().to_string();
            let mut tree_state =
                TreeState::new(root_session_id.clone(), config.max_resident_subagents);
            if let Some(root_node) = tree_state.nodes_by_session.get_mut(&root_session_id) {
                root_node.session_path = Some(root_ref.session_path().display().to_string());
            }
            for record in &boot.records {
                tree_state.nodes_by_session.insert(
                    record.session_id.clone(),
                    TreeNode::from_record_v2(record),
                );
                tree_state.path_to_session.insert(
                    record.canonical_path.clone(),
                    PathEntry::Committed(record.session_id.clone()),
                );
            }

            let root_taint = root_ref
                .caller_taint()
                .unwrap_or_else(|| Arc::new(CallerTaintSession::new(root_session_id.clone())));
            let mut live_handles = HashMap::new();
            live_handles.insert(
                root_session_id.clone(),
                LiveHandle {
                    runtime_gen: 1,
                    session_ref: root_ref.clone(),
                    handle: None,
                    drain_lock: Arc::new(tokio::sync::Mutex::new(())),
                    caller_taint: Some(root_taint),
                    partial_text: Arc::new(Mutex::new(String::new())),
                    event_stop: CancellationToken::new(),
                    event_done: Arc::new(Notify::new()),
                    event_task: None,
                },
            );

            let user_checkpoint = Arc::new(SessionCheckpointTaint::new(root_ref.command_sender()));
            let taint_coordinator = CallerTaintCoordinator::new(
                Some(user_checkpoint),
                Arc::new(boot.store.clone()),
            );

            let live_root_policy = root_ref.live_root_policy();

            let shared = Arc::new(SharedTree {
                root_session_id,
                root_ref,
                tree: Arc::new(Mutex::new(tree_state)),
                fence: Arc::new(TreeAdmissionFence::new()),
                shutdown_cancel: CancellationToken::new(),
                terminal_tasks: TaskTracker::new(),
                turn_settled: Arc::new(Notify::new()),
                store: boot.store,
                factory,
                config_resolver,
                role_catalog: config.role_catalog,
                default_thinking_level: config.default_thinking_level,
                wait_bounds: config.wait_bounds,
                taint_coordinator,
                live_handles: Mutex::new(live_handles),
                pending_initial_turns: Mutex::new(HashMap::new()),
                live_root_policy,
                child_control_factory: Mutex::new(None),
                test_gate: Mutex::new(None),
                drain_gate: Mutex::new(None),
                #[cfg(test)]
                pending_check_gate: Mutex::new(None),
                #[cfg(test)]
                rollback_taint_gate: Mutex::new(None),
                #[cfg(test)]
                interrupt_gate: Mutex::new(None),
                #[cfg(test)]
                inject_note_drain_error: Mutex::new(None),
                wait_hooks: Mutex::new(WaitTestHooks::default()),
            });

            let weak_shared = Arc::downgrade(&shared);
            *root
                .hub()
                .prompt_started
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(move |prompt_id: &str| {
                if let Some(shared) = weak_shared.upgrade() {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let root_id = state.root_session_id().to_string();
                    if let Some(node) = state.nodes_by_session.get_mut(&root_id) {
                        node.status = AgentStatus::Running;
                    }
                    if let Some(rt) = state.runtimes_by_session.get_mut(&root_id) {
                        rt.active_turn_id = Some(prompt_id.to_string());
                    }
                }
            }));

            let weak_end = Arc::downgrade(&shared);
            *root
                .hub()
                .turn_ended
                .lock()
                .unwrap_or_else(|p| p.into_inner()) =
                Some(Arc::new(move |turn_id: &str, outcome: &TurnOutcome| {
                    if let Some(shared) = weak_end.upgrade() {
                        update_root_status_on_turn_end(&shared, turn_id, outcome);
                    }
                }));

            if let Some(rewind) = root.rewind_state() {
                let probe_shared = Arc::downgrade(&shared);
                rewind.set_open_agents_probe(Arc::new(move || {
                    probe_shared.upgrade().is_some_and(|s| {
                        s.tree
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .has_open_agents()
                    })
                }));
                let close_shared = Arc::downgrade(&shared);
                let cancel_shared = Arc::downgrade(&shared);
                let rewind_scope = Arc::new(Mutex::new(None::<TreeBarrierScope>));
                let close_scope = Arc::clone(&rewind_scope);
                let restore_scope = Arc::clone(&rewind_scope);
                rewind.set_admission(Some(RewindAdmission {
                    close: Arc::new(move || {
                        if let Some(s) = close_shared.upgrade() {
                            let mut slot = close_scope.lock().unwrap_or_else(|p| p.into_inner());
                            if slot.is_none() {
                                *slot = Some(TreeBarrierScope::enter(&s));
                            }
                        }
                    }),
                    restore: Arc::new(move || {
                        let _ = restore_scope
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take();
                    }),
                    cancel_uncommitted: Arc::new(move || {
                        let s = cancel_shared.upgrade();
                        Box::pin(async move {
                            let Some(s) = s else {
                                return Ok(());
                            };
                            // Actively wake and cancel any uncommitted in-flight ops holding a barrier/fence token.
                            s.fence.cancel_barriers();
                            let settled = tokio::time::timeout(Duration::from_secs(5), async {
                                s.fence.wait().await;
                                loop {
                                    let uncommitted = {
                                        let state =
                                            s.tree.lock().unwrap_or_else(|p| p.into_inner());
                                        state.reserved_slots() > 0
                                            || state
                                                .path_to_session
                                                .values()
                                                .any(|e| matches!(e, PathEntry::ReservedPlaceholder))
                                    };
                                    if !uncommitted {
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                            })
                            .await;
                            match settled {
                                Ok(()) => Ok(()),
                                Err(_) => Err("in-flight subagent attempt did not finish".into()),
                            }
                        })
                    }),
                }));
            }

            let manager = Self { shared };
            root.cleanup_coordinator().bind_manager(manager.clone());
            manager
        }

        pub fn with_child_control_factory<F>(self, factory: F) -> Self
        where
            F: Fn(&str) -> Arc<dyn AgentControl> + Send + Sync + 'static,
        {
            *self
                .shared
                .child_control_factory
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(factory));
            self
        }

        pub fn drainer_for_session(&self, session_id: &str) -> Arc<dyn AgentInboxDrainer> {
            let runtime_gen = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .runtimes_by_session
                    .get(session_id)
                    .map(|rt| rt.runtime_gen)
                    .unwrap_or(1)
            };
            NodeInboxDrainer::for_session(&self.shared, session_id.to_string(), runtime_gen)
        }

        pub fn caller_taint_for_session(&self, session_id: &str) -> Option<Arc<CallerTaintSession>> {
            self.shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .and_then(|live| live.caller_taint.clone())
        }

        pub fn set_test_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .test_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        pub fn set_drain_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .drain_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_pending_check_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .pending_check_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_rollback_taint_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .rollback_taint_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_interrupt_test_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .interrupt_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_inject_note_drain_error(&self, err: Option<String>) {
            *self
                .shared
                .inject_note_drain_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = err;
        }

        #[cfg(test)]
        pub fn sampled_before_push_len(&self, session_id: &str) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get(session_id)
                .map(|node| node.sampled_before_push.len())
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub fn in_flight_delivery_count(&self, session_id: &str) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get(session_id)
                .map(|node| node.in_flight_delivery_count)
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub fn has_pending_early_terminal(&self, session_id: &str) -> bool {
            self.shared
                .pending_initial_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .is_some_and(|entry| entry.early_terminal.is_some())
        }

        pub fn set_wait_hooks(&self, hooks: WaitTestHooks) {
            *self
                .shared
                .wait_hooks
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = hooks;
        }

        pub fn store(&self) -> &SubagentStore {
            &self.shared.store
        }

        pub fn store_directory(&self) -> &std::path::Path {
            self.shared.store.directory()
        }

        pub fn root_session_id(&self) -> &str {
            &self.shared.root_session_id
        }

        pub fn root_control(&self) -> Arc<AgentControlView> {
            control_view::root_control(self)
        }

        pub fn child_control_for(
            &self,
            caller_session_id: impl Into<String>,
            caller_path: AgentPath,
        ) -> Arc<AgentControlView> {
            control_view::child_control_for(self, caller_session_id, caller_path)
        }

        pub fn control_for_session(
            &self,
            caller_session_id: &str,
        ) -> Result<Arc<AgentControlView>, SubagentError> {
            let path_str = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .nodes_by_session
                    .get(caller_session_id)
                    .map(|n| n.canonical_path.clone())
                    .ok_or(SubagentError::NotFound)?
            };
            let parsed = AgentPath::parse_absolute(&path_str)
                .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
            Ok(self.child_control_for(caller_session_id, parsed))
        }

        pub fn has_open_agents(&self) -> bool {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .has_open_agents()
        }

        #[cfg(test)]
        pub fn set_child_shutdown_test_hold(
            &self,
            session_id: &str,
            hold: Option<crate::session::ShutdownTestHold>,
        ) {
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(live) = handles.get(session_id) {
                if let Some(ref handle) = live.handle {
                    handle.set_shutdown_test_hold(hold);
                }
            }
        }

        #[cfg(test)]
        pub fn pin_residency_for_test(&self, session_id: &str) -> Option<OwnedRwLockReadGuard<()>> {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state
                .runtimes_by_session
                .get(session_id)
                .and_then(|rt| rt.try_pin_residency())
        }

        #[cfg(test)]
        pub fn last_used_seq_for_test(&self, session_id: &str) -> Option<u64> {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get(session_id)
                .map(|n| n.last_used_seq)
        }

        #[cfg(test)]
        pub fn set_session_path_for_test(&self, session_id: &str, path: Option<String>) {
            if let Some(node) = self
                .shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get_mut(session_id)
            {
                node.session_path = path;
            }
        }

        #[cfg(test)]
        pub fn insert_fake_resident_for_list_test(&self, sid: String, path: String, task_name: String, gen: u64) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let mut node = TreeNode::new_child(
                self.shared.root_session_id.clone(),
                sid.clone(),
                self.shared.root_session_id.clone(),
                path.clone(),
                task_name,
                "default".to_string(),
                ForkTurns::None,
                tools::ToolScope::All,
            );
            node.status = AgentStatus::Completed;
            state.nodes_by_session.insert(sid.clone(), node);
            state.path_to_session.insert(path, PathEntry::Committed(sid.clone()));
            state.runtimes_by_session.insert(sid, ResidentRuntime::new(gen));
        }

        #[cfg(test)]
        pub fn remove_fake_resident_for_list_test(&self, sid: &str, path: &str) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state.nodes_by_session.remove(sid);
            state.path_to_session.remove(path);
            state.runtimes_by_session.remove(sid);
        }

        pub fn resident_subagent_count(&self) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resident_subagent_count()
        }

        pub fn reserved_slots(&self) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reserved_slots()
        }

        pub fn resolve_target(
            &self,
            caller_session_id: &str,
            raw_target: &str,
        ) -> Result<String, SubagentError> {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resolve_target(caller_session_id, raw_target)
        }

        pub fn snapshot(&self, session_id: &str) -> Option<AgentSnapshotV2> {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let node = state.nodes_by_session.get(session_id)?;
            let resident = state.runtimes_by_session.contains_key(session_id);
            Some(node.to_snapshot_v2(resident))
        }

        pub fn pending_inbox_len(&self, session_id: &str) -> usize {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state
                .nodes_by_session
                .get(session_id)
                .map(|node| node.inbox.pending_envelopes().len())
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub fn mark_node_unresumable_for_test(
            &self,
            session_id: &str,
            status: AgentStatus,
            failure: Option<ReloadConfigError>,
        ) {
            let record = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.unload_runtime(session_id);
                let Some(node) = state.nodes_by_session.get_mut(session_id) else {
                    return;
                };
                node.status = status;
                node.resumable = false;
                node.reload_failure = failure;
                node.updated_at = utc_now();
                node_to_record_v2(node, false).ok()
            };
            self.shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(session_id);
            if let Some(rec) = record {
                let _ = self.shared.store.write_record_v2(&rec);
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn spawn_agent(
            &self,
            caller_session_id: &str,
            task_name: &str,
            message: String,
            agent_type: Option<&str>,
            fork_turns: ForkTurns,
            model: Option<&str>,
            reasoning_effort: Option<&str>,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            cancel: &CancellationToken,
        ) -> Result<AgentSpawnResult, SubagentError> {
            AgentPath::validate_task_name(task_name)
                .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
            validate_message_text(&message)?;
            validate_call_id(caller_call_id)?;
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }

            let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
            let op_key = IdempotencyKey::new(caller_session_id, caller_call_id);
            let op_fp = OpFingerprint::spawn(
                caller_session_id,
                task_name,
                &message,
                agent_type,
                fork_turns,
                model,
                reasoning_effort,
            );
            let op_guard = match TreeState::begin_op(&self.shared.tree, op_key, op_fp)? {
                OpAdmission::Accepted(CachedOpResult::Spawn(res)) => return Ok(res),
                OpAdmission::Accepted(_) => {
                    return Err(SubagentError::InvalidArguments(
                        "idempotency key reused with mismatched operation kind".into(),
                    ))
                }
                OpAdmission::Waiter(mut waiter) => {
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                        _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        res = waiter.wait() => res?,
                    };
                    return match result {
                        CachedOpResult::Spawn(res) => Ok(res),
                        _ => Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        )),
                    };
                }
                OpAdmission::Owner(guard) => guard,
            };

            let role = match fork::resolve_role(&self.shared.role_catalog, agent_type) {
                Ok(role) => role,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let caller_res: Result<(SessionRef, String, Option<Arc<CallerTaintSession>>), SubagentError> = (|| {
                let caller_path = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open(&state)?;
                    let caller_node = state
                        .nodes_by_session
                        .get(caller_session_id)
                        .ok_or(SubagentError::NotFound)?;
                    if caller_node.status == AgentStatus::Shutdown {
                        return Err(SubagentError::ShuttingDown);
                    }
                    if !caller_node.is_root()
                        && caller_node
                            .creation_config
                            .as_ref()
                            .is_some_and(|cfg| !cfg.can_delegate)
                    {
                        return Err(SubagentError::InvalidArguments(
                            "caller agent role is not permitted to spawn subagents".into(),
                        ));
                    }
                    caller_node.canonical_path.clone()
                };

                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let live = handles.get(caller_session_id).ok_or_else(|| {
                    SubagentError::Runtime("caller session is not resident".into())
                })?;
                Ok((
                    live.session_ref.clone(),
                    caller_path,
                    live.caller_taint.clone(),
                ))
            })();

            let (caller_ref, caller_path, caller_taint_session) = match caller_res {
                Ok(v) => v,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let path_guard =
                match TreeState::reserve_path(&self.shared.tree, caller_session_id, task_name) {
                    Ok(guard) => guard,
                    Err(err) => {
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                };
            let canonical_path = path_guard.canonical_path().to_string();

            let fork_snap = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    drop(path_guard);
                    op_guard.rollback(SubagentError::Cancelled);
                    return Err(SubagentError::Cancelled);
                }
                _ = barrier_cancel.cancelled() => {
                    drop(path_guard);
                    op_guard.rollback(SubagentError::ShuttingDown);
                    return Err(SubagentError::ShuttingDown);
                }
                _ = self.shared.shutdown_cancel.cancelled() => {
                    drop(path_guard);
                    op_guard.rollback(SubagentError::ShuttingDown);
                    return Err(SubagentError::ShuttingDown);
                }
                res = caller_ref.snapshot_for_fork() => match res {
                    Ok(snap) => snap,
                    Err(msg) => {
                        let err = SubagentError::Runtime(msg);
                        drop(path_guard);
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            };

            if let Err(err) = fork::resolve_child_route_and_effort(
                &fork_snap.child_config.route,
                fork_snap.child_config.thinking_level,
                &fork_snap.child_config.routes,
                &role,
                fork_turns,
                model,
                reasoning_effort,
                self.shared.default_thinking_level,
            ) {
                drop(path_guard);
                op_guard.rollback(err.clone());
                return Err(err);
            }

            let spawn_excluded = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.collect_ancestors_and_self(&[caller_session_id])
            };
            let slot_guard = match reserve_residency_slot_with_eviction(
                &self.shared,
                &spawn_excluded,
                cancel,
                &barrier_cancel,
            )
            .await
            {
                Ok(slot) => slot,
                Err(err) => {
                    drop(path_guard);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let exec_permit = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                match state.acquire_execution_permit() {
                    Ok(permit) => Arc::new(permit),
                    Err(err) => {
                        drop(state);
                        drop(slot_guard);
                        drop(path_guard);
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            };

            if let Err(err) = self
                .pause_gate(SpawnPause::BeforeTaint, cancel, &barrier_cancel)
                .await
            {
                drop(exec_permit);
                drop(slot_guard);
                drop(path_guard);
                op_guard.rollback(err.clone());
                return Err(err);
            }

            let origin = resolve_caller_origin(
                &self.shared,
                caller_session_id,
                caller_turn_id,
                caller_call_id,
                caller_taint_session.as_ref(),
            );
            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(&origin, TurnEffectKind::SpawnAgent)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    let err = SubagentError::Runtime(msg);
                    drop(exec_permit);
                    drop(slot_guard);
                    drop(path_guard);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let child_handle_slot = Arc::new(Mutex::new(None));
            let staged_slot = Arc::new(Mutex::new(None));
            let mut pending = PendingSpawnGuard::new(
                fence_token,
                &self.shared,
                op_guard,
                path_guard,
                slot_guard,
                Arc::clone(&exec_permit),
                taint_guard,
                Arc::clone(&child_handle_slot),
                Arc::clone(&staged_slot),
            );

            let runtime_gen = self
                .shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .allocate_runtime_gen();
            let waiting_counter = Arc::new(AtomicUsize::new(0));
            let node_drainer =
                NodeInboxDrainer::for_staged(&self.shared, Arc::clone(&staged_slot), runtime_gen);
            let live_root_policy = self
                .shared
                .live_root_policy
                .clone()
                .or_else(|| self.shared.root_ref.live_root_policy());
            let custom_control = self
                .shared
                .child_control_factory
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .map(|mk| mk(&canonical_path));
            let default_control_slot = if custom_control.is_none() {
                Some(AgentControlSlot::new())
            } else {
                None
            };
            let child_control_slot = custom_control.or_else(|| {
                default_control_slot
                    .as_ref()
                    .map(|slot| Arc::clone(slot) as Arc<dyn AgentControl>)
            });

            let req = V2SpawnRequest {
                parent_config: fork_snap.child_config,
                parent_items: fork_snap.items,
                parent_is_mid_turn: fork_snap.is_mid_turn,
                parent_session_path: fork_snap.session_path,
                parent_session_id: caller_session_id.to_string(),
                parent_path: caller_path.clone(),
                root_session_id: self.shared.root_session_id.clone(),
                agent_path: canonical_path.clone(),
                initial_task: message.clone(),
                agent_type: agent_type.map(ToString::to_string),
                fork_turns,
                model: model.map(ToString::to_string),
                reasoning_effort: reasoning_effort.map(ToString::to_string),
                role_catalog: self.shared.role_catalog.clone(),
                default_thinking_level: self.shared.default_thinking_level,
                live_root_policy,
                caller_taint: None,
                inbox_drainer: Some(node_drainer),
                waiting_counter: Some(Arc::clone(&waiting_counter)),
                child_control_slot,
            };

            let created = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                res = self.shared.factory.create_tracked_v2(
                    req,
                    Arc::clone(&child_handle_slot),
                    Some(Arc::clone(&staged_slot)),
                ) => res,
            };
            let spawned = match created {
                Ok(spawned) => spawned,
                Err(err) => {
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            };

            let child_handle = child_handle_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            let Some(child_handle) = child_handle else {
                let err = SubagentError::Runtime("child session handle missing".into());
                pending.rollback_now(err.clone()).await;
                return Err(err);
            };
            let child_session_id = spawned.artifacts.session_id.clone();
            if let Some(ref slot) = default_control_slot {
                let bind_res: Result<(), SubagentError> = AgentPath::parse_absolute(&canonical_path)
                    .map_err(|err| SubagentError::InvalidArguments(err.to_string()))
                    .and_then(|parsed_path| {
                        slot.bind(control_view::child_control_for(
                            self,
                            child_session_id.clone(),
                            parsed_path,
                        ))
                    });
                if let Err(err) = bind_res {
                    pending.owned_handle = Some(child_handle);
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            }
            let child_ref = child_handle.session_ref();
            let child_cmd_tx = child_handle.command_sender();
            let child_taint = child_handle.caller_taint();
            let child_events = match child_handle.subscribe() {
                Ok(rx) => rx,
                Err(_) => {
                    pending.owned_handle = Some(child_handle);
                    let err = SubagentError::Runtime("child events unavailable".into());
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            };

            let now = utc_now();
            let mut node = TreeNode::new_child(
                self.shared.root_session_id.clone(),
                child_session_id.clone(),
                caller_session_id.to_string(),
                canonical_path.clone(),
                task_name.to_string(),
                spawned.config.role.name.clone(),
                fork_turns,
                spawned.config.effective_tool_scope.clone(),
            );
            node.creation_config = Some(spawned.config.reload_spec.clone());
            node.session_path = Some(spawned.artifacts.session_path.display().to_string());
            node.created_at = now.clone();
            node.updated_at = now;

            let initial_msg_id = uuid::Uuid::now_v7().to_string();
            let turn_id = uuid::Uuid::now_v7().to_string();
            let initial_draft = AgentMessageDraft {
                message_id: initial_msg_id.clone(),
                sender_session_id: caller_session_id.to_string(),
                sender_path: caller_path.clone(),
                recipient_session_id: child_session_id.clone(),
                recipient_path: canonical_path.clone(),
                kind: AgentMessageKind::Followup,
                turn_id: Some(turn_id.clone()),
                status: None,
                body: message,
                truncated: false,
            };
            let inbox_seq = node.inbox.enqueue(initial_draft, DeliveryTiming::Queue);
            node.activity_log.push(
                Some(inbox_seq),
                Some(initial_msg_id.clone()),
                caller_path,
                AgentMessageKind::Followup,
                Some(turn_id.clone()),
                "initial task",
            );
            let pending_record = match node_to_record_v2(&node, false) {
                Ok(rec) => rec,
                Err(err) => {
                    pending.owned_handle = Some(child_handle);
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            };
            if let Err(err) = self.shared.store.write_record_v2(&pending_record) {
                pending.owned_handle = Some(child_handle);
                pending.rollback_now(err.clone()).await;
                return Err(err);
            }

            let partial_text = Arc::new(Mutex::new(String::new()));
            let event_stop = CancellationToken::new();
            let event_done = Arc::new(Notify::new());
            let event_task = spawn_child_event_task(
                Arc::clone(&self.shared),
                child_session_id.clone(),
                runtime_gen,
                child_events,
                Arc::clone(&partial_text),
                event_stop.clone(),
                Arc::clone(&event_done),
            );

            {
                let mut live = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                live.insert(
                    child_session_id.clone(),
                    LiveHandle {
                        runtime_gen,
                        session_ref: child_ref,
                        handle: Some(child_handle),
                        drain_lock: Arc::new(tokio::sync::Mutex::new(())),
                        caller_taint: child_taint,
                        partial_text,
                        event_stop,
                        event_done,
                        event_task: Some(event_task),
                    },
                );
            }
            {
                let mut pending_init = self
                    .shared
                    .pending_initial_turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                pending_init.insert(
                    child_session_id.clone(),
                    PendingInitialTurn {
                        runtime_gen,
                        turn_id: turn_id.clone(),
                        early_terminal: None,
                    },
                );
            }
            let caller_shutting_down = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let shutting_down = state.admission_mode() != AdmissionMode::Open
                    || state
                        .nodes_by_session
                        .get(caller_session_id)
                        .is_some_and(|n| n.status == AgentStatus::Shutdown);
                if !shutting_down {
                    state.nodes_by_session.insert(child_session_id.clone(), node);
                }
                shutting_down
            };
            if caller_shutting_down {
                pending.rollback_now(SubagentError::ShuttingDown).await;
                return Err(SubagentError::ShuttingDown);
            }
            pending.inserted_node_sid = Some(child_session_id.clone());

            let (accept_tx, mut accept_rx) = oneshot::channel();
            if child_cmd_tx
                .send(SessionCommand::DrainAgentInbox {
                    wake_if_idle: true,
                    turn_id: Some(turn_id.clone()),
                    origin_message_id: Some(initial_msg_id),
                    execution_permit: Some(Arc::clone(&exec_permit) as Arc<dyn Any + Send + Sync>),
                    accept: accept_tx,
                })
                .is_err()
            {
                let err = SubagentError::Runtime("session actor closed".into());
                pending.rollback_now(err.clone()).await;
                return Err(err);
            }

            if let Err(err) = self
                .pause_gate(SpawnPause::BeforeAcceptObserve, cancel, &barrier_cancel)
                .await
            {
                if let Some(_admitted) = check_cancelled_accept(&mut accept_rx) {
                    // Accepted before cancel: fall through and commit receipt.
                    return self
                        .finalize_spawn_commit(
                            pending,
                            &child_session_id,
                            runtime_gen,
                            &turn_id,
                            caller_session_id,
                            &exec_permit,
                            waiting_counter,
                            canonical_path,
                            true,
                        )
                        .await;
                }
                pending.rollback_now(err.clone()).await;
                return Err(err);
            }

            let accept_outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, &mut accept_rx) => Ok(res),
            };
            let cancelled_after_accept = match accept_outcome {
                Ok(Ok(Ok(Ok(_admitted)))) => false,
                Ok(Ok(Ok(Err(msg)))) => {
                    let err = SubagentError::Runtime(msg);
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
                Ok(Ok(Err(_))) => {
                    let err = SubagentError::Runtime("session actor closed".into());
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
                Ok(Err(_)) => {
                    let err = SubagentError::Runtime("timed out waiting for child accept".into());
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
                Err(cancel_err) => {
                    if check_cancelled_accept(&mut accept_rx).is_some() {
                        true
                    } else {
                        pending.rollback_now(cancel_err.clone()).await;
                        return Err(cancel_err);
                    }
                }
            };

            self.finalize_spawn_commit(
                pending,
                &child_session_id,
                runtime_gen,
                &turn_id,
                caller_session_id,
                &exec_permit,
                waiting_counter,
                canonical_path,
                cancelled_after_accept,
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        async fn finalize_spawn_commit(
            &self,
            mut pending: PendingSpawnGuard,
            child_session_id: &str,
            runtime_gen: u64,
            turn_id: &str,
            caller_session_id: &str,
            exec_permit: &Arc<ExecutionPermit>,
            waiting_counter: Arc<AtomicUsize>,
            canonical_path: String,
            cancelled_after_accept: bool,
        ) -> Result<AgentSpawnResult, SubagentError> {
            self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                .await;

            let pre_commit_shutting_down = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.admission_mode() == AdmissionMode::Closed
                    || state
                        .nodes_by_session
                        .get(caller_session_id)
                        .is_some_and(|n| n.status == AgentStatus::Shutdown)
            };
            if pre_commit_shutting_down {
                pending.rollback_now(SubagentError::ShuttingDown).await;
                return Err(SubagentError::ShuttingDown);
            }

            if let Some(taint) = pending.taint_guard.take() {
                if let Err(msg) = taint.finalize().await {
                    // Accepted already occurred; log/keep conservative mark or return error?
                    // Taint persistence failure should not duplicate child, keep conservative.
                    let _ = msg;
                }
            }

            let mut runtime = ResidentRuntime::new(runtime_gen);
            runtime.permission_waiting_count = waiting_counter;

            let result = AgentSpawnResult {
                task_name: canonical_path,
            };

            let commit_outcome: Result<(Option<AgentRecordV2>, Option<(TurnOutcome, bool)>), (SubagentError, bool)> = {
                let mut pending_init = self
                    .shared
                    .pending_initial_turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let early = pending_init
                    .remove(child_session_id)
                    .and_then(|e| e.early_terminal);
                drop(pending_init);

                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let caller_shutting_down = state.admission_mode() == AdmissionMode::Closed
                    || state
                        .nodes_by_session
                        .get(caller_session_id)
                        .is_some_and(|n| n.status == AgentStatus::Shutdown);
                if caller_shutting_down {
                    Err((SubagentError::ShuttingDown, true))
                } else {
                    let rec_res: Result<(Option<AgentRecordV2>, Option<(TurnOutcome, bool)>), SubagentError> = (|| {
                        let mut path_guard = pending.path_guard.take().expect("path guard");
                        let slot_guard = pending.slot_guard.take().expect("slot guard");

                        if let Some(node) = state.nodes_by_session.get_mut(child_session_id) {
                            node.status = AgentStatus::Running;
                            node.resumable = true;
                            node.updated_at = utc_now();
                        }
                        path_guard.commit_in_lock(&mut state, child_session_id.to_string())?;
                        slot_guard.commit(&mut state, child_session_id.to_string(), runtime)?;
                        state.record_turn_started(
                            child_session_id,
                            runtime_gen,
                            turn_id,
                            Some(caller_session_id.to_string()),
                            Some(exec_permit.as_ref()),
                        )?;
                        let mut early_dispatch = None;
                        if let Some((outcome, allow_chain)) = early {
                            let _ = state.finish_turn_and_claim_next(
                                child_session_id,
                                turn_id,
                                &outcome,
                                allow_chain,
                            );
                            if let Some(node) = state.nodes_by_session.get_mut(child_session_id) {
                                node.resumable = node.session_path.is_some()
                                    && node.status != AgentStatus::Shutdown
                                    && node.reload_failure.is_none();
                            }
                            let stopping_or_closed =
                                state.admission_mode() != AdmissionMode::Open
                                    || self.shared.fence.is_closed();
                            early_dispatch = Some((outcome, stopping_or_closed));
                        }
                        state.touch_lru(caller_session_id);
                        let mut op_guard = pending.op_guard.take().expect("op guard");
                        op_guard.commit_in_lock(&mut state, CachedOpResult::Spawn(result.clone()));

                        let rec = state
                            .nodes_by_session
                            .get(child_session_id)
                            .and_then(|node| node_to_record_v2(node, true).ok());
                        Ok((rec, early_dispatch))
                    })();
                    match rec_res {
                        Ok(v) => Ok(v),
                        Err(err) => {
                            if let Some(mut op_guard) = pending.op_guard.take() {
                                op_guard.rollback_in_lock(&mut state, err.clone());
                            }
                            Err((err, false))
                        }
                    }
                }
            };
            let (record_to_write, early_terminal_dispatch) = match commit_outcome {
                Ok(v) => v,
                Err((err, true)) => {
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
                Err((err, false)) => {
                    pending.disarm();
                    return Err(err);
                }
            };

            if let Some(rec) = record_to_write {
                let _ = self.shared.store.write_record_v2(&rec);
            }
            if let Some((outcome, stopping_or_closed)) = early_terminal_dispatch {
                let shared_term = Arc::clone(&self.shared);
                let sid = child_session_id.to_string();
                let tid = turn_id.to_string();
                self.shared.terminal_tasks.spawn(async move {
                    let (st, body) =
                        turn_status_and_body_from_outcome(&outcome, "", stopping_or_closed);
                    route_turn_terminal_shared(&shared_term, &sid, runtime_gen, &tid, st, body, false)
                        .await;
                });
            }
            pending.disarm();

            if cancelled_after_accept {
                Err(SubagentError::Cancelled)
            } else {
                Ok(result)
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn send_agent_message(
            &self,
            caller_session_id: &str,
            target: &str,
            mode: AgentMessageMode,
            message: String,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            cancel: &CancellationToken,
        ) -> Result<AgentSendResult, SubagentError> {
            match AgentPath::root().resolve(target) {
                Ok(_) => {}
                Err(PathError::NonPathId) => return Err(SubagentError::NotFound),
                Err(PathError::InvalidPath(detail)) => {
                    return Err(SubagentError::InvalidArguments(detail))
                }
            }
            validate_message_text(&message)?;
            validate_call_id(caller_call_id)?;
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }

            let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
            let op_key = IdempotencyKey::new(caller_session_id, caller_call_id);
            let op_fp = OpFingerprint::send(caller_session_id, target, mode, &message);
            let op_guard = match TreeState::begin_op(&self.shared.tree, op_key, op_fp)? {
                OpAdmission::Accepted(CachedOpResult::Send(res)) => return Ok(res),
                OpAdmission::Accepted(_) => {
                    return Err(SubagentError::InvalidArguments(
                        "idempotency key reused with mismatched operation kind".into(),
                    ))
                }
                OpAdmission::Waiter(mut waiter) => {
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                        _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        res = waiter.wait() => res?,
                    };
                    return match result {
                        CachedOpResult::Send(res) => Ok(res),
                        _ => Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        )),
                    };
                }
                OpAdmission::Owner(guard) => guard,
            };

            let target_res: Result<(String, String, String, bool, Arc<tokio::sync::Mutex<()>>), SubagentError> = (|| {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let sender_path = state
                    .nodes_by_session
                    .get(caller_session_id)
                    .ok_or(SubagentError::NotFound)?
                    .canonical_path
                    .clone();
                let target_sid = state.resolve_target(caller_session_id, target)?;
                let target_node = state
                    .nodes_by_session
                    .get(&target_sid)
                    .ok_or(SubagentError::NotFound)?;
                let is_root = target_node.is_root();
                if is_root && mode != AgentMessageMode::Note {
                    return Err(SubagentError::InvalidArguments(
                        "follow-up tasks cannot target /root; only mode='note' is allowed".into(),
                    ));
                }
                if !is_root {
                    validate_non_root_send_eligible(&state, target_node)?;
                }
                Ok((
                    target_sid,
                    sender_path,
                    target_node.canonical_path.clone(),
                    is_root,
                    Arc::clone(&target_node.reload_lock),
                ))
            })();

            let (target_sid, sender_path, recipient_path, is_target_root, reload_lock) =
                match target_res {
                    Ok(v) => v,
                    Err(err) => {
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                };

            let caller_taint_session = self.caller_taint_for_session(caller_session_id);
            let origin = resolve_caller_origin(
                &self.shared,
                caller_session_id,
                caller_turn_id,
                caller_call_id,
                caller_taint_session.as_ref(),
            );
            let message_id = uuid::Uuid::now_v7().to_string();
            let draft = AgentMessageDraft {
                message_id: message_id.clone(),
                sender_session_id: caller_session_id.to_string(),
                sender_path: sender_path.clone(),
                recipient_session_id: target_sid.clone(),
                recipient_path,
                kind: match mode {
                    AgentMessageMode::Note => AgentMessageKind::Message,
                    AgentMessageMode::Steer | AgentMessageMode::Queue => AgentMessageKind::Followup,
                },
                turn_id: None,
                status: None,
                body: message,
                truncated: false,
            };

            if mode == AgentMessageMode::Note {
                return self
                    .send_note_inner(
                        fence_token,
                        op_guard,
                        &origin,
                        &target_sid,
                        is_target_root,
                        &sender_path,
                        draft,
                        cancel,
                        &barrier_cancel,
                    )
                    .await;
            }

            // Steer / Queue: ensure target is resident & pinned (reloading with double-check if unloaded).
            let (pin, runtime_gen) = match self
                .ensure_resident_and_pinned(
                    Some(caller_session_id),
                    &target_sid,
                    &reload_lock,
                    cancel,
                    &barrier_cancel,
                )
                .await
            {
                Ok(pinned) => pinned,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            // Check whether child channel is already closed before side effects.
            let target_handle_ref = {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(&target_sid)
                    .filter(|live| live.runtime_gen == runtime_gen)
                    .map(|live| live.session_ref.clone())
            };
            let Some(target_ref) = target_handle_ref else {
                drop(pin);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            };
            if target_ref.command_sender().is_closed() {
                drop(pin);
                purge_dead_child_runtime(&self.shared, &target_sid, runtime_gen);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            }

            // Begin provisional taint before mutating inbox / starting turn.
            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(&origin, TurnEffectKind::SendAgentMessage)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    drop(pin);
                    let err = SubagentError::Runtime(msg);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            enum SendPlan {
                Running {
                    inbox_seq: u64,
                },
                WakeIdle {
                    turn_id: String,
                    prev_status: AgentStatus,
                    inbox_seq: u64,
                    exec_permit: Arc<ExecutionPermit>,
                },
            }

            let plan_res: Result<SendPlan, SubagentError> = (|| {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let rt_ok = state
                    .runtimes_by_session
                    .get(&target_sid)
                    .is_some_and(|rt| rt.runtime_gen == runtime_gen && !rt.stopping);
                if !rt_ok {
                    return Err(SubagentError::Runtime(
                        "target runtime no longer resident".into(),
                    ));
                }
                let is_running = state
                    .runtimes_by_session
                    .get(&target_sid)
                    .is_some_and(|rt| rt.active_turn_id.is_some())
                    || state
                        .nodes_by_session
                        .get(&target_sid)
                        .is_some_and(|n| n.status == AgentStatus::Running);

                if is_running {
                    let node = state
                        .nodes_by_session
                        .get_mut(&target_sid)
                        .ok_or(SubagentError::NotFound)?;
                    let seq = node.inbox.enqueue(draft, DeliveryTiming::from(mode));
                    node.activity_log.push(
                        Some(seq),
                        Some(message_id.clone()),
                        sender_path.clone(),
                        AgentMessageKind::Followup,
                        None,
                        if mode == AgentMessageMode::Steer {
                            "steer followup"
                        } else {
                            "queued followup"
                        },
                    );
                    state.touch_lru(&target_sid);
                    Ok(SendPlan::Running { inbox_seq: seq })
                } else {
                    let exec_permit = Arc::new(state.acquire_execution_permit()?);
                    let turn_id = uuid::Uuid::now_v7().to_string();
                    let (seq, prev_status) = {
                        let node = state
                            .nodes_by_session
                            .get_mut(&target_sid)
                            .ok_or(SubagentError::NotFound)?;
                        let prev_status = node.status;
                        let seq = node.inbox.enqueue(draft, DeliveryTiming::from(mode));
                        node.in_flight_delivery_count += 1;
                        (seq, prev_status)
                    };
                    if let Err(err) = state.record_turn_started(
                        &target_sid,
                        runtime_gen,
                        &turn_id,
                        Some(caller_session_id.to_string()),
                        Some(exec_permit.as_ref()),
                    ) {
                        if let Some(node) = state.nodes_by_session.get_mut(&target_sid) {
                            node.in_flight_delivery_count =
                                node.in_flight_delivery_count.saturating_sub(1);
                            node.inbox.commit_delivered(&[seq]);
                        }
                        return Err(err);
                    }
                    Ok(SendPlan::WakeIdle {
                        turn_id,
                        prev_status,
                        inbox_seq: seq,
                        exec_permit,
                    })
                }
            })();

            let plan = match plan_res {
                Ok(plan) => plan,
                Err(err) => {
                    drop(pin);
                    let _ = taint_guard.rollback_pre_accept().await;
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let send_result = AgentSendResult {
                accepted: true,
                message_id: message_id.clone(),
            };

            match plan {
                SendPlan::Running { inbox_seq } => {
                    let pending = PendingSendGuard::new(
                        fence_token,
                        &self.shared,
                        op_guard,
                        Some(pin),
                        None,
                        taint_guard,
                        SendPhase::AcceptedBeforeCommit {
                            target_sid,
                            message_id,
                            sender_path,
                            inbox_seq,
                            kind: AgentMessageKind::Followup,
                            turn_id: None,
                            summary: if mode == AgentMessageMode::Steer {
                                "steer followup"
                            } else {
                                "queued followup"
                            },
                            activity_recorded: true,
                            result: send_result.clone(),
                        },
                    );
                    self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                        .await;
                    Ok(pending.commit_now().await)
                }
                SendPlan::WakeIdle {
                    turn_id,
                    prev_status,
                    inbox_seq,
                    exec_permit,
                } => {
                    let summary = if mode == AgentMessageMode::Steer {
                        "steer followup"
                    } else {
                        "queued followup"
                    };
                    let mut pending = PendingSendGuard::new(
                        fence_token,
                        &self.shared,
                        op_guard,
                        Some(pin),
                        Some(Arc::clone(&exec_permit)),
                        taint_guard,
                        SendPhase::PreAcceptWakeIdle {
                            target_sid: target_sid.clone(),
                            runtime_gen,
                            turn_id: turn_id.clone(),
                            prev_status,
                            inbox_seq,
                            message_id: message_id.clone(),
                            sender_path: sender_path.clone(),
                            mode,
                            accept_state: AcceptRxState::NotSent,
                        },
                    );

                    if let Err(err) = self
                        .pause_gate(SpawnPause::BeforeInitialSubmit, cancel, &barrier_cancel)
                        .await
                    {
                        pending.rollback_now(err.clone(), false).await;
                        return Err(err);
                    }

                    let (accept_tx, accept_rx) = oneshot::channel();
                    if target_ref
                        .command_sender()
                        .send(SessionCommand::DrainAgentInbox {
                            wake_if_idle: true,
                            turn_id: Some(turn_id.clone()),
                            origin_message_id: Some(message_id.clone()),
                            execution_permit: Some(
                                Arc::clone(&exec_permit) as Arc<dyn Any + Send + Sync>
                            ),
                            accept: accept_tx,
                        })
                        .is_err()
                    {
                        let err = SubagentError::Runtime("session actor closed".into());
                        pending.rollback_now(err.clone(), true).await;
                        return Err(err);
                    }
                    pending.set_accept_rx(accept_rx);

                    if let Err(err) = self
                        .pause_gate(SpawnPause::BeforeAcceptObserve, cancel, &barrier_cancel)
                        .await
                    {
                        match pending.probe_and_mark_accept(true) {
                            AcceptProbeVerdict::Accepted => {
                                record_accepted_send_activity(
                                    &self.shared,
                                    &target_sid,
                                    inbox_seq,
                                    &message_id,
                                    &sender_path,
                                    AgentMessageKind::Followup,
                                    Some(turn_id),
                                    summary,
                                );
                                pending.set_accepted_before_commit(true, send_result);
                                let _ = pending.commit_now().await;
                                return Err(err);
                            }
                            AcceptProbeVerdict::Rejected { actor_closed, .. } => {
                                pending.rollback_now(err.clone(), actor_closed).await;
                                return Err(err);
                            }
                            AcceptProbeVerdict::CheckPendingOnly => {
                                pending.rollback_now(err.clone(), false).await;
                                return Err(err);
                            }
                        }
                    }

                    enum WakeAcceptOutcome {
                        Accepted { cancelled_after_accept: bool },
                        Rejected { err: SubagentError, purge_dead: bool },
                    }

                    let wake_outcome = {
                        let accept_res = {
                            let rx = pending.accept_rx_mut().expect("rx set");
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                                res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx) => Ok(res),
                            }
                        };
                        match accept_res {
                            Ok(Ok(Ok(Ok(_)))) => {
                                pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                WakeAcceptOutcome::Accepted {
                                    cancelled_after_accept: false,
                                }
                            }
                            Ok(Ok(Ok(Err(msg)))) => {
                                let is_closed = msg.contains("session actor closed")
                                    || msg.contains("shut down");
                                let actor_closed =
                                    is_closed && target_sid != self.shared.root_session_id;
                                let err = SubagentError::Runtime(msg);
                                pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                    err: err.clone(),
                                    actor_closed,
                                });
                                WakeAcceptOutcome::Rejected {
                                    err,
                                    purge_dead: actor_closed,
                                }
                            }
                            Ok(Ok(Err(_))) => {
                                let err = SubagentError::Runtime("session actor closed".into());
                                pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                    err: err.clone(),
                                    actor_closed: true,
                                });
                                WakeAcceptOutcome::Rejected {
                                    err,
                                    purge_dead: true,
                                }
                            }
                            Ok(Err(_)) => match pending.probe_and_mark_accept(true) {
                                AcceptProbeVerdict::Accepted => WakeAcceptOutcome::Accepted {
                                    cancelled_after_accept: false,
                                },
                                AcceptProbeVerdict::Rejected { err, actor_closed } => {
                                    WakeAcceptOutcome::Rejected {
                                        err,
                                        purge_dead: actor_closed,
                                    }
                                }
                                AcceptProbeVerdict::CheckPendingOnly => {
                                    WakeAcceptOutcome::Rejected {
                                        err: SubagentError::Runtime(
                                            "timed out waiting for target accept".into(),
                                        ),
                                        purge_dead: false,
                                    }
                                }
                            },
                            Err(cancel_err) => match pending.probe_and_mark_accept(true) {
                                AcceptProbeVerdict::Accepted => WakeAcceptOutcome::Accepted {
                                    cancelled_after_accept: true,
                                },
                                AcceptProbeVerdict::Rejected { actor_closed, .. } => {
                                    WakeAcceptOutcome::Rejected {
                                        err: cancel_err,
                                        purge_dead: actor_closed,
                                    }
                                }
                                AcceptProbeVerdict::CheckPendingOnly => {
                                    WakeAcceptOutcome::Rejected {
                                        err: cancel_err,
                                        purge_dead: false,
                                    }
                                }
                            },
                        }
                    };

                    let cancelled_after_accept = match wake_outcome {
                        WakeAcceptOutcome::Accepted {
                            cancelled_after_accept,
                        } => cancelled_after_accept,
                        WakeAcceptOutcome::Rejected { err, purge_dead } => {
                            pending.rollback_now(err.clone(), purge_dead).await;
                            return Err(err);
                        }
                    };

                    record_accepted_send_activity(
                        &self.shared,
                        &target_sid,
                        inbox_seq,
                        &message_id,
                        &sender_path,
                        AgentMessageKind::Followup,
                        Some(turn_id),
                        summary,
                    );
                    pending.set_accepted_before_commit(true, send_result.clone());

                    self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                        .await;
                    let committed = pending.commit_now().await;
                    if cancelled_after_accept {
                        Err(SubagentError::Cancelled)
                    } else {
                        Ok(committed)
                    }
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        async fn send_note_inner(
            &self,
            fence_token: TaskTrackerToken,
            op_guard: OpGuard,
            origin: &CallerTurnOrigin,
            target_sid: &str,
            is_target_root: bool,
            sender_path: &str,
            draft: AgentMessageDraft,
            cancel: &CancellationToken,
            barrier_cancel: &CancellationToken,
        ) -> Result<AgentSendResult, SubagentError> {
            let message_id = draft.message_id.clone();

            // Pin runtime if currently resident (without reloading if unloaded).
            let pin_res: Result<(Option<OwnedRwLockReadGuard<()>>, Option<u64>), SubagentError> = (|| {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let node = state
                    .nodes_by_session
                    .get(target_sid)
                    .ok_or(SubagentError::NotFound)?;
                if !is_target_root {
                    validate_non_root_send_eligible(&state, node)?;
                }
                if let Some(rt) = state.runtimes_by_session.get(target_sid) {
                    Ok((rt.try_pin_residency(), Some(rt.runtime_gen)))
                } else {
                    Ok((None, None))
                }
            })();

            let (pin, resident_gen) = match pin_res {
                Ok(v) => v,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let target_ref_if_resident = if pin.is_some() {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(target_sid)
                    .filter(|live| Some(live.runtime_gen) == resident_gen)
                    .map(|live| live.session_ref.clone())
            } else {
                None
            };

            if !is_target_root {
                if let Some(ref tref) = target_ref_if_resident {
                    if tref.command_sender().is_closed() {
                        drop(pin);
                        if let Some(gen) = resident_gen {
                            purge_dead_child_runtime(&self.shared, target_sid, gen);
                        }
                        let err = SubagentError::Runtime("session actor closed".into());
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            }

            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(origin, TurnEffectKind::SendAgentMessage)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    drop(pin);
                    let err = SubagentError::Runtime(msg);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let enqueue_res: Result<(u64, Option<SessionRef>), SubagentError> = (|| {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let still_resident_same_gen = resident_gen.is_some()
                    && state
                        .runtimes_by_session
                        .get(target_sid)
                        .is_some_and(|rt| Some(rt.runtime_gen) == resident_gen);
                let is_idle_resident = still_resident_same_gen
                    && pin.is_some()
                    && state.runtimes_by_session.get(target_sid).is_some_and(|rt| {
                        rt.active_turn_id.is_none() && !rt.stopping
                    })
                    && state
                        .nodes_by_session
                        .get(target_sid)
                        .is_some_and(|n| n.status != AgentStatus::Running);

                // Re-validate eligibility under the same lock right before enqueuing.
                let node = state
                    .nodes_by_session
                    .get(target_sid)
                    .ok_or(SubagentError::NotFound)?;
                if !is_target_root {
                    validate_non_root_send_eligible(&state, node)?;
                }

                let node = state.nodes_by_session.get_mut(target_sid).expect("checked");
                let seq = node.inbox.enqueue(draft, DeliveryTiming::Note);
                if is_idle_resident {
                    node.in_flight_delivery_count += 1;
                } else {
                    // For running/unloaded targets, record activity atomically with inbox enqueue
                    // so mid-turn drain_ready/on_sampling_submitted never precedes activity_log.
                    node.activity_log.push(
                        Some(seq),
                        Some(message_id.clone()),
                        sender_path,
                        AgentMessageKind::Message,
                        None,
                        "note received",
                    );
                }
                state.touch_lru(target_sid);
                Ok((
                    seq,
                    if is_idle_resident {
                        target_ref_if_resident
                    } else {
                        None
                    },
                ))
            })();

            let (inbox_seq, idle_flush_ref) = match enqueue_res {
                Ok(v) => v,
                Err(err) => {
                    drop(pin);
                    let _ = taint_guard.rollback_pre_accept().await;
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let send_result = AgentSendResult {
                accepted: true,
                message_id: message_id.clone(),
            };

            let pending = if let Some(tref) = idle_flush_ref {
                let mut pending = PendingSendGuard::new(
                    fence_token,
                    &self.shared,
                    op_guard,
                    pin,
                    None,
                    taint_guard,
                    SendPhase::PreAcceptIdleNote {
                        target_sid: target_sid.to_string(),
                        resident_gen,
                        is_target_root,
                        inbox_seq,
                        message_id: message_id.clone(),
                        sender_path: sender_path.to_string(),
                        accept_state: AcceptRxState::NotSent,
                    },
                );

                if let Err(err) = self
                    .pause_gate(SpawnPause::BeforeInitialSubmit, cancel, barrier_cancel)
                    .await
                {
                    pending.rollback_now(err.clone(), false).await;
                    return Err(err);
                }

                let (accept_tx, accept_rx) = oneshot::channel();
                if tref
                    .command_sender()
                    .send(SessionCommand::DrainAgentInbox {
                        wake_if_idle: false,
                        turn_id: None,
                        origin_message_id: None,
                        execution_permit: None,
                        accept: accept_tx,
                    })
                    .is_err()
                {
                    let err = SubagentError::Runtime("session actor closed".into());
                    pending.rollback_now(err.clone(), !is_target_root).await;
                    return Err(err);
                }
                pending.set_accept_rx(accept_rx);

                if let Err(err) = self
                    .pause_gate(SpawnPause::BeforeAcceptObserve, cancel, barrier_cancel)
                    .await
                {
                    let accepted = match pending.probe_and_mark_accept(!is_target_root) {
                        AcceptProbeVerdict::Accepted => true,
                        AcceptProbeVerdict::Rejected {
                            err: probe_err,
                            actor_closed: true,
                        } => {
                            pending.rollback_now(probe_err, !is_target_root).await;
                            return Err(err);
                        }
                        AcceptProbeVerdict::Rejected {
                            actor_closed: false,
                            ..
                        }
                        | AcceptProbeVerdict::CheckPendingOnly => {
                            // `accept_state` is updated BEFORE this `.await` so Future drops here
                            // still run `is_inbox_seq_still_pending` without killing live actors.
                            !is_inbox_seq_still_pending(
                                &self.shared,
                                target_sid,
                                resident_gen,
                                inbox_seq,
                            )
                            .await
                        }
                    };
                    if accepted {
                        record_accepted_send_activity(
                            &self.shared,
                            target_sid,
                            inbox_seq,
                            &message_id,
                            sender_path,
                            AgentMessageKind::Message,
                            None,
                            "note received",
                        );
                        pending.set_accepted_before_commit(true, send_result);
                        let _ = pending.commit_now().await;
                        return Err(err);
                    }
                    pending.rollback_now(err.clone(), false).await;
                    return Err(err);
                }

                enum NoteOutcome {
                    Accepted { cancelled_after_accept: bool },
                    Rejected { err: SubagentError, purge_dead: bool },
                }

                let outcome = {
                    let res = {
                        let rx = pending.accept_rx_mut().expect("rx set");
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                            _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                            _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                            res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx) => Ok(res),
                        }
                    };
                    match res {
                        Ok(Ok(Ok(Ok(_)))) => {
                            pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                            NoteOutcome::Accepted {
                                cancelled_after_accept: false,
                            }
                        }
                        Ok(Ok(Ok(Err(msg)))) => {
                            let is_closed =
                                msg.contains("session actor closed") || msg.contains("shut down");
                            let actor_closed = is_closed && !is_target_root;
                            let runtime_err = SubagentError::Runtime(msg);
                            pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                err: runtime_err.clone(),
                                actor_closed,
                            });
                            if is_closed {
                                NoteOutcome::Rejected {
                                    err: runtime_err,
                                    purge_dead: !is_target_root,
                                }
                            } else {
                                // `accept_rx` is already consumed and `accept_state` is now
                                // `ConsumedRejected { actor_closed: false }` BEFORE `.await`:
                                // dropping here checks `is_inbox_seq_still_pending` and never
                                // re-probes `oneshot` or purges a healthy child runtime.
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: false,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err: runtime_err,
                                        purge_dead: false,
                                    }
                                }
                            }
                        }
                        Ok(Ok(Err(_))) => {
                            let err = SubagentError::Runtime("session actor closed".into());
                            pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                err: err.clone(),
                                actor_closed: !is_target_root,
                            });
                            NoteOutcome::Rejected {
                                err,
                                purge_dead: !is_target_root,
                            }
                        }
                        Ok(Err(_)) => match pending.probe_and_mark_accept(!is_target_root) {
                            AcceptProbeVerdict::Accepted => NoteOutcome::Accepted {
                                cancelled_after_accept: false,
                            },
                            AcceptProbeVerdict::Rejected {
                                err,
                                actor_closed: true,
                            } => NoteOutcome::Rejected {
                                err,
                                purge_dead: !is_target_root,
                            },
                            AcceptProbeVerdict::Rejected {
                                err,
                                actor_closed: false,
                            } => {
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: false,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err,
                                        purge_dead: false,
                                    }
                                }
                            }
                            AcceptProbeVerdict::CheckPendingOnly => {
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: false,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err: SubagentError::Runtime(
                                            "timed out waiting for idle note flush".into(),
                                        ),
                                        purge_dead: false,
                                    }
                                }
                            }
                        },
                        Err(cancel_err) => match pending.probe_and_mark_accept(!is_target_root) {
                            AcceptProbeVerdict::Accepted => NoteOutcome::Accepted {
                                cancelled_after_accept: true,
                            },
                            AcceptProbeVerdict::Rejected {
                                actor_closed: true,
                                ..
                            } => NoteOutcome::Rejected {
                                err: cancel_err,
                                purge_dead: !is_target_root,
                            },
                            AcceptProbeVerdict::Rejected {
                                actor_closed: false,
                                ..
                            }
                            | AcceptProbeVerdict::CheckPendingOnly => {
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: true,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err: cancel_err,
                                        purge_dead: false,
                                    }
                                }
                            }
                        },
                    }
                };

                match outcome {
                    NoteOutcome::Accepted {
                        cancelled_after_accept,
                    } => {
                        record_accepted_send_activity(
                            &self.shared,
                            target_sid,
                            inbox_seq,
                            &message_id,
                            sender_path,
                            AgentMessageKind::Message,
                            None,
                            "note received",
                        );
                        pending.set_accepted_before_commit(true, send_result.clone());
                        if cancelled_after_accept {
                            let _ = pending.commit_now().await;
                            return Err(SubagentError::Cancelled);
                        }
                        pending
                    }
                    NoteOutcome::Rejected { err, purge_dead } => {
                        pending.rollback_now(err.clone(), purge_dead).await;
                        return Err(err);
                    }
                }
            } else {
                PendingSendGuard::new(
                    fence_token,
                    &self.shared,
                    op_guard,
                    pin,
                    None,
                    taint_guard,
                    SendPhase::AcceptedBeforeCommit {
                        target_sid: target_sid.to_string(),
                        message_id: message_id.clone(),
                        sender_path: sender_path.to_string(),
                        inbox_seq,
                        kind: AgentMessageKind::Message,
                        turn_id: None,
                        summary: "note received",
                        activity_recorded: true,
                        result: send_result.clone(),
                    },
                )
            };

            self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                .await;
            Ok(pending.commit_now().await)
        }

        async fn ensure_resident_and_pinned(
            &self,
            caller_session_id: Option<&str>,
            target_sid: &str,
            reload_lock: &Arc<tokio::sync::Mutex<()>>,
            cancel: &CancellationToken,
            barrier_cancel: &CancellationToken,
        ) -> Result<(OwnedRwLockReadGuard<()>, u64), SubagentError> {
            loop {
                let fast = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open(&state)?;
                    let Some(node) = state.nodes_by_session.get(target_sid) else {
                        return Err(SubagentError::NotFound);
                    };
                    validate_non_root_send_eligible(&state, node)?;
                    if let Some(rt) = state.runtimes_by_session.get(target_sid) {
                        if rt.stopping {
                            None
                        } else {
                            rt.try_pin_residency().map(|pin| (pin, rt.runtime_gen))
                        }
                    } else {
                        None
                    }
                };
                if let Some(pinned) = fast {
                    return Ok(pinned);
                }

                let _reload_guard = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    guard = reload_lock.lock() => guard,
                };

                // Double-check after acquiring per-node reload_lock: a concurrent caller
                // may have finished reloading this node while we waited.
                let double_checked = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open(&state)?;
                    let Some(node) = state.nodes_by_session.get(target_sid) else {
                        return Err(SubagentError::NotFound);
                    };
                    validate_non_root_send_eligible(&state, node)?;
                    if let Some(rt) = state.runtimes_by_session.get(target_sid) {
                        if rt.stopping {
                            return Err(SubagentError::ShuttingDown);
                        }
                        rt.try_pin_residency().map(|pin| (pin, rt.runtime_gen))
                    } else {
                        None
                    }
                };
                if let Some(pinned) = double_checked {
                    return Ok(pinned);
                }

                // Still unloaded: reserve a residency slot (with LRU eviction loop) and reload!
                let reload_excluded = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    match caller_session_id {
                        Some(caller_sid) => state.collect_ancestors_and_self(&[caller_sid, target_sid]),
                        None => state.collect_ancestors_and_self(&[target_sid]),
                    }
                };
                let slot_guard = reserve_residency_slot_with_eviction(
                    &self.shared,
                    &reload_excluded,
                    cancel,
                    barrier_cancel,
                )
                .await?;

                // Re-read creation config & metadata after eviction wait.
                let (saved_cfg, session_path, canonical_path, parent_session_id) = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open(&state)?;
                    let Some(node) = state.nodes_by_session.get(target_sid) else {
                        return Err(SubagentError::NotFound);
                    };
                    validate_non_root_send_eligible(&state, node)?;
                    let Some(cfg) = node.creation_config.clone() else {
                        return Err(SubagentError::NotResumable(
                            "missing creation configuration".into(),
                        ));
                    };
                    let Some(path) = node.session_path.clone() else {
                        return Err(SubagentError::NotResumable(
                            "missing session transcript path".into(),
                        ));
                    };
                    let Some(parent_sid) = node.parent_session_id.clone() else {
                        return Err(SubagentError::InvalidArguments(
                            "cannot reload /root".into(),
                        ));
                    };
                    (cfg, PathBuf::from(path), node.canonical_path.clone(), parent_sid)
                };

                let resolved = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    res = self.shared.config_resolver.resolve(&saved_cfg) => res,
                };
                let config = match resolved {
                    Ok(cfg) => match self.shared.config_resolver.preflight_runtime(&cfg) {
                        Ok(()) => cfg,
                        Err(reload_err) => {
                            mark_reload_failed(&self.shared, target_sid, reload_err);
                            return Err(SubagentError::NotResumable(
                                reload_err.as_str().to_string(),
                            ));
                        }
                    },
                    Err(reload_err) => {
                        mark_reload_failed(&self.shared, target_sid, reload_err);
                        return Err(SubagentError::NotResumable(reload_err.as_str().to_string()));
                    }
                };

                let runtime_gen = self
                    .shared
                    .tree
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .allocate_runtime_gen();
                let runtime = ResidentRuntime::new(runtime_gen);
                let waiting_counter = Arc::clone(&runtime.permission_waiting_count);
                let pin = runtime
                    .try_pin_residency()
                    .expect("brand-new runtime must be pinnable");

                let node_drainer = NodeInboxDrainer::for_session(
                    &self.shared,
                    target_sid.to_string(),
                    runtime_gen,
                );
                let caller_taint = Arc::new(CallerTaintSession::new(target_sid.to_string()));
                let live_root_policy = self
                    .shared
                    .live_root_policy
                    .clone()
                    .or_else(|| self.shared.root_ref.live_root_policy());
                let child_control_slot = self
                    .shared
                    .child_control_factory
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .map(|mk| mk(&canonical_path))
                    .or_else(|| {
                        AgentPath::parse_absolute(&canonical_path).ok().map(|path| {
                            control_view::child_control_for(self, target_sid, path)
                                as Arc<dyn AgentControl>
                        })
                    });

                let reload_req = V2ReloadRequest {
                    config,
                    session_path,
                    root_session_id: self.shared.root_session_id.clone(),
                    parent_session_id,
                    session_id: target_sid.to_string(),
                    agent_path: canonical_path,
                    role_catalog: self.shared.role_catalog.clone(),
                    live_root_policy,
                    caller_taint: Some(Arc::clone(&caller_taint)),
                    inbox_drainer: Some(node_drainer),
                    waiting_counter: Some(waiting_counter),
                    child_control_slot,
                };

                let handle = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        // Note: factory.reload_v2 awaits load_child_chat_v2; if cancelled at await,
                        // start_v2's synchronous finish_child_session_v2 did not run yet.
                        return Err(SubagentError::Cancelled);
                    }
                    _ = barrier_cancel.cancelled() => {
                        return Err(SubagentError::ShuttingDown);
                    }
                    _ = self.shared.shutdown_cancel.cancelled() => {
                        return Err(SubagentError::ShuttingDown);
                    }
                    res = self.shared.factory.reload_v2(reload_req) => res?,
                };

                let child_ref = handle.session_ref();
                let child_events = handle
                    .subscribe()
                    .map_err(|_| SubagentError::Runtime("reloaded child events unavailable".into()))?;
                let partial_text = Arc::new(Mutex::new(String::new()));
                let event_stop = CancellationToken::new();
                let event_done = Arc::new(Notify::new());
                let event_task = spawn_child_event_task(
                    Arc::clone(&self.shared),
                    target_sid.to_string(),
                    runtime_gen,
                    child_events,
                    Arc::clone(&partial_text),
                    event_stop.clone(),
                    Arc::clone(&event_done),
                );

                {
                    let mut handles = self
                        .shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    handles.insert(
                        target_sid.to_string(),
                        LiveHandle {
                            runtime_gen,
                            session_ref: child_ref,
                            handle: Some(handle),
                            drain_lock: Arc::new(tokio::sync::Mutex::new(())),
                            caller_taint: Some(caller_taint),
                            partial_text,
                            event_stop,
                            event_done,
                            event_task: Some(event_task),
                        },
                    );
                }

                let rec = {
                    let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    slot_guard.commit(&mut state, target_sid.to_string(), runtime)?;
                    state.touch_lru(target_sid);
                    if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
                        node.reload_failure = None;
                        node.resumable = true;
                        node.updated_at = utc_now();
                        node_to_record_v2(node, true).ok()
                    } else {
                        None
                    }
                };
                if let Some(rec) = rec {
                    let _ = self.shared.store.write_record_v2(&rec);
                }
                return Ok((pin, runtime_gen));
            }
        }

        pub async fn wait_agent(
            &self,
            caller_session_id: &str,
            timeout_ms: Option<u64>,
            cancel: &CancellationToken,
        ) -> Result<AgentWaitResult, SubagentError> {
            let (effective_ms, clamped) = match timeout_ms {
                None => (self.shared.wait_bounds.default_ms, false),
                Some(ms) if ms > self.shared.wait_bounds.max_ms => {
                    return Err(SubagentError::InvalidArguments(format!(
                        "timeout_ms must be between 0 and {} ms.",
                        self.shared.wait_bounds.max_ms
                    )));
                }
                Some(ms) if ms < self.shared.wait_bounds.min_ms => {
                    (self.shared.wait_bounds.min_ms, true)
                }
                Some(ms) => (ms, false),
            };
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            if self.shared.fence.is_closed() {
                return Err(SubagentError::ShuttingDown);
            }
            let barrier_cancel = self.shared.fence.barrier_token();

            let (activity_notify, is_root) = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(node) = state.nodes_by_session.get(caller_session_id) else {
                    return Err(SubagentError::NotFound);
                };
                (node.activity_log.notify(), node.is_root())
            };
            let parent_input = self.shared.root_ref.parent_input();
            let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_ms);

            loop {
                // Subscribe to notifiers BEFORE checking pending input or NodeActivityLog!
                let activity_notified = activity_notify.notified();
                tokio::pin!(activity_notified);
                activity_notified.as_mut().enable();

                let parent_notified = parent_input.notify().notified();
                tokio::pin!(parent_notified);
                if is_root {
                    parent_notified.as_mut().enable();
                }

                let hooks = self
                    .shared
                    .wait_hooks
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(ref gate) = hooks.after_subscribe_before_recheck {
                    super::park_wait_gate(
                        gate,
                        cancel,
                        &CancellationToken::new(),
                    )
                    .await?;
                }

                if is_root && parent_input.is_pending() {
                    return Ok(AgentWaitResult {
                        message: format_wait_message(
                            clamped,
                            effective_ms,
                            "Wait interrupted by new input.".to_string(),
                        ),
                        timed_out: false,
                    });
                }

                let claimed = {
                    let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let Some(node) = state.nodes_by_session.get_mut(caller_session_id) else {
                        return Err(SubagentError::NotFound);
                    };
                    node.activity_log.claim_new()
                };
                if !claimed.is_empty() {
                    let summary = format_activity_summary(&claimed);
                    return Ok(AgentWaitResult {
                        message: format_wait_message(clamped, effective_ms, summary),
                        timed_out: false,
                    });
                }

                if tokio::time::Instant::now() >= deadline {
                    return Ok(AgentWaitResult {
                        message: format_wait_message(
                            clamped,
                            effective_ms,
                            format!(
                                "Timed out after {effective_ms} ms with no new agent activity."
                            ),
                        ),
                        timed_out: true,
                    });
                }

                if let Some(ref gate) = hooks.after_recheck_before_park {
                    super::park_wait_gate(gate, cancel, &barrier_cancel).await?;
                }
                if let Some(ref parked) = hooks.parked {
                    parked.notify_one();
                }

                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = &mut parent_notified, if is_root => {
                        if parent_input.is_pending() {
                            return Ok(AgentWaitResult {
                                message: format_wait_message(
                                    clamped,
                                    effective_ms,
                                    "Wait interrupted by new input.".to_string(),
                                ),
                                timed_out: false,
                            });
                        }
                    }
                    _ = &mut activity_notified => {}
                    _ = tokio::time::sleep_until(deadline) => {
                        if is_root && parent_input.is_pending() {
                            return Ok(AgentWaitResult {
                                message: format_wait_message(
                                    clamped,
                                    effective_ms,
                                    "Wait interrupted by new input.".to_string(),
                                ),
                                timed_out: false,
                            });
                        }
                        let claimed = {
                            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                            let Some(node) = state.nodes_by_session.get_mut(caller_session_id) else {
                                return Err(SubagentError::NotFound);
                            };
                            node.activity_log.claim_new()
                        };
                        if !claimed.is_empty() {
                            let summary = format_activity_summary(&claimed);
                            return Ok(AgentWaitResult {
                                message: format_wait_message(clamped, effective_ms, summary),
                                timed_out: false,
                            });
                        }
                        return Ok(AgentWaitResult {
                            message: format_wait_message(
                                clamped,
                                effective_ms,
                                format!("Timed out after {effective_ms} ms with no new agent activity."),
                            ),
                            timed_out: true,
                        });
                    }
                }
            }
        }

        pub async fn interrupt_agent(
            &self,
            caller_session_id: &str,
            target: &str,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
        ) -> Result<AgentInterruptResult, SubagentError> {
            validate_call_id(caller_call_id)?;
            let _fence_token = self.shared.fence.admit_start()?;

            let op_key = IdempotencyKey::new(caller_session_id, caller_call_id);
            let op_fp = OpFingerprint::interrupt(caller_session_id, target);

            enum InterruptSetup {
                Accepted(AgentInterruptResult),
                Waiter(super::super::tree::OpWaiter),
                NoOp(AgentInterruptResult),
                Active {
                    op_guard: OpGuard,
                    target_sid: String,
                    runtime_gen: u64,
                    active_turn_id: Option<String>,
                    pin: OwnedRwLockReadGuard<()>,
                },
            }

            let setup = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                match state.begin_op_in_lock(op_key.clone(), op_fp)? {
                    super::super::tree::RawOpAdmission::Accepted(CachedOpResult::Interrupt(res)) => {
                        InterruptSetup::Accepted(res)
                    }
                    super::super::tree::RawOpAdmission::Accepted(_) => {
                        return Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        ));
                    }
                    super::super::tree::RawOpAdmission::Waiter(waiter) => {
                        InterruptSetup::Waiter(waiter)
                    }
                    super::super::tree::RawOpAdmission::Owner(token) => {
                        enum ActiveOrNoOp {
                            NoOp(AgentInterruptResult),
                            Active {
                                target_sid: String,
                                runtime_gen: u64,
                                active_turn_id: Option<String>,
                                pin: OwnedRwLockReadGuard<()>,
                            },
                        }
                        let check_res: Result<ActiveOrNoOp, SubagentError> = (|| {
                            ensure_open(&state)?;
                            let target_sid = state.resolve_target(caller_session_id, target)?;
                            if target_sid == self.shared.root_session_id {
                                return Err(SubagentError::InvalidArguments(
                                    "cannot interrupt /root".into(),
                                ));
                            }
                            if target_sid == caller_session_id {
                                return Err(SubagentError::InvalidArguments(
                                    "agent cannot interrupt itself".into(),
                                ));
                            }
                            let target_node = state
                                .nodes_by_session
                                .get(&target_sid)
                                .ok_or(SubagentError::NotFound)?;
                            let previous_status = target_node.status;
                            let Some(rt) = state.runtimes_by_session.get(&target_sid) else {
                                return Ok(ActiveOrNoOp::NoOp(AgentInterruptResult {
                                    previous_status,
                                }));
                            };
                            if rt.stopping {
                                return Err(SubagentError::ShuttingDown);
                            }
                            let is_running = rt.active_turn_id.is_some()
                                || previous_status == AgentStatus::Running;
                            if !is_running {
                                return Ok(ActiveOrNoOp::NoOp(AgentInterruptResult {
                                    previous_status,
                                }));
                            }
                            let runtime_gen = rt.runtime_gen;
                            let active_turn_id = rt.active_turn_id.clone();
                            let Some(pin) = rt.try_pin_residency() else {
                                return Err(SubagentError::ShuttingDown);
                            };
                            Ok(ActiveOrNoOp::Active {
                                target_sid,
                                runtime_gen,
                                active_turn_id,
                                pin,
                            })
                        })();
                        match check_res {
                            Ok(ActiveOrNoOp::NoOp(res)) => {
                                state.finish_op_ephemeral_ok(
                                    &token.key,
                                    token.attempt_id,
                                    CachedOpResult::Interrupt(res.clone()),
                                );
                                InterruptSetup::NoOp(res)
                            }
                            Ok(ActiveOrNoOp::Active {
                                target_sid,
                                runtime_gen,
                                active_turn_id,
                                pin,
                            }) => InterruptSetup::Active {
                                op_guard: token.into_guard(&self.shared.tree),
                                target_sid,
                                runtime_gen,
                                active_turn_id,
                                pin,
                            },
                            Err(err) => {
                                state.rollback_op(&token.key, token.attempt_id, err.clone());
                                return Err(err);
                            }
                        }
                    }
                }
            };

            let (op_guard, target_sid, runtime_gen, active_turn_id, pin) = match setup {
                InterruptSetup::Accepted(res) | InterruptSetup::NoOp(res) => return Ok(res),
                InterruptSetup::Waiter(mut waiter) => {
                    return match waiter.wait().await? {
                        CachedOpResult::Interrupt(res) => Ok(res),
                        _ => Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        )),
                    };
                }
                InterruptSetup::Active {
                    op_guard,
                    target_sid,
                    runtime_gen,
                    active_turn_id,
                    pin,
                    ..
                } => (op_guard, target_sid, runtime_gen, active_turn_id, pin),
            };

            let session_ref = {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(&target_sid)
                    .filter(|live| live.runtime_gen == runtime_gen)
                    .map(|live| live.session_ref.clone())
            };
            let Some(session_ref) = session_ref else {
                drop(pin);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            };
            if session_ref.command_sender().is_closed() {
                drop(pin);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            }

            let caller_taint_session = self.caller_taint_for_session(caller_session_id);
            let origin = resolve_caller_origin(
                &self.shared,
                caller_session_id,
                caller_turn_id,
                caller_call_id,
                caller_taint_session.as_ref(),
            );
            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(&origin, TurnEffectKind::InterruptAgent)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    drop(pin);
                    let err = SubagentError::Runtime(msg);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            #[cfg(test)]
            {
                park_optional_gate(&self.shared.interrupt_gate).await;
            }

            // Re-verify target is still running on the same generation after async taint setup.
            let still_running = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let rt_ok = state.runtimes_by_session.get(&target_sid).is_some_and(|rt| {
                    rt.runtime_gen == runtime_gen
                        && !rt.stopping
                        && (rt.active_turn_id.is_some()
                            || state
                                .nodes_by_session
                                .get(&target_sid)
                                .is_some_and(|n| n.status == AgentStatus::Running))
                });
                let cur_status = state
                    .nodes_by_session
                    .get(&target_sid)
                    .map(|n| n.status)
                    .unwrap_or(AgentStatus::Interrupted);
                (rt_ok, cur_status)
            };
            if !still_running.0 {
                return finish_noop_interrupt(pin, taint_guard, op_guard, still_running.1).await;
            }

            let (tx, rx) = oneshot::channel();
            if session_ref
                .command_sender()
                .send(SessionCommand::Cancel {
                    drop_queue: false,
                    quiet_drop: false,
                    respond_to: tx,
                })
                .is_err()
            {
                drop(pin);
                let _ = taint_guard.rollback_pre_accept().await;
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            }

            if rx.await.is_err() {
                // Check if actor closed during cancel before settling turn.
                let settled = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state
                        .runtimes_by_session
                        .get(&target_sid)
                        .is_none_or(|rt| {
                            rt.runtime_gen != runtime_gen
                                || rt.active_turn_id.as_deref() != active_turn_id.as_deref()
                        })
                };
                if !settled {
                    drop(pin);
                    let _ = taint_guard.rollback_pre_accept().await;
                    let err = SubagentError::Runtime("session actor closed".into());
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            }

            // Wait until `on_turn_finished_and_claim_next` settles the interrupted turn.
            loop {
                let notified = self.shared.turn_settled.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let settled = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let rt_settled = match state.runtimes_by_session.get(&target_sid) {
                        None => true,
                        Some(rt) => {
                            rt.runtime_gen != runtime_gen
                                || rt.active_turn_id.as_deref() != active_turn_id.as_deref()
                                || (rt.active_turn_id.is_none()
                                    && state
                                        .nodes_by_session
                                        .get(&target_sid)
                                        .is_some_and(|n| n.status != AgentStatus::Running))
                        }
                    };
                    rt_settled || session_ref.command_sender().is_closed()
                };
                if settled {
                    break;
                }
                notified.await;
            }

            // Distinguish whether Cancel actually interrupted the turn vs raced after normal completion.
            let (effective, observed_status) = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let node = state.nodes_by_session.get(&target_sid);
                let status = node.map(|n| n.status).unwrap_or(AgentStatus::Interrupted);
                let finished_normally_before_cancel = active_turn_id.as_deref().is_some()
                    && node.is_some_and(|n| {
                        n.last_turn_id.as_deref() == active_turn_id.as_deref()
                            && matches!(status, AgentStatus::Completed | AgentStatus::Errored)
                    })
                    && state
                        .runtimes_by_session
                        .get(&target_sid)
                        .is_some_and(|rt| rt.active_turn_id.is_none());
                (!finished_normally_before_cancel && status != AgentStatus::Shutdown, status)
            };

            if !effective {
                return finish_noop_interrupt(pin, taint_guard, op_guard, observed_status).await;
            }
            drop(pin);

            let _ = taint_guard.finalize().await;
            let result = AgentInterruptResult {
                previous_status: AgentStatus::Running,
            };
            op_guard.commit(CachedOpResult::Interrupt(result.clone()));
            Ok(result)
        }

        pub async fn list_agents(
            &self,
            caller_session_id: &str,
            path_prefix: Option<&str>,
        ) -> Result<AgentListResult, SubagentError> {
            let agents = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.list_resident_agents(caller_session_id, path_prefix)?
            };
            let result = AgentListResult { agents };
            let encoded = serde_json::to_vec(&result)
                .map_err(|err| SubagentError::Runtime(err.to_string()))?;
            if encoded.len() > MAX_DISPLAY_BYTES {
                return Err(SubagentError::ResultTooLarge(
                    "Agent list exceeds 16 KiB; retry with a narrower path_prefix.".to_string(),
                ));
            }
            Ok(result)
        }

        pub async fn terminate_agent(
            &self,
            target_path: &str,
        ) -> Result<TreeCleanupReport, SubagentError> {
            let resolved = match AgentPath::root().resolve(target_path) {
                Ok(path) => path,
                Err(PathError::NonPathId) => return Err(SubagentError::NotFound),
                Err(PathError::InvalidPath(detail)) => {
                    return Err(SubagentError::InvalidArguments(detail))
                }
            };
            if resolved.is_root() {
                return Err(SubagentError::InvalidArguments(
                    "cannot terminate /root".into(),
                ));
            }

            let _fence_token = self.shared.fence.admit_start()?;

            let mut subtree: Vec<(usize, String, String, Arc<tokio::sync::Mutex<()>>)> = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let Some(PathEntry::Committed(_)) = state.path_to_session.get(resolved.as_str())
                else {
                    return Err(SubagentError::NotFound);
                };

                let mut matched = Vec::new();
                for (sid, node) in &mut state.nodes_by_session {
                    if node.is_root() {
                        continue;
                    }
                    let Ok(node_path) = AgentPath::parse_absolute(&node.canonical_path) else {
                        continue;
                    };
                    if !node_path.matches_prefix(&resolved) {
                        continue;
                    }
                    node.status = AgentStatus::Shutdown;
                    node.resumable = false;
                    node.inbox.clear_pending_followups();
                    node.updated_at = utc_now();
                    matched.push((
                        node_path.depth(),
                        sid.clone(),
                        node.canonical_path.clone(),
                        Arc::clone(&node.reload_lock),
                    ));
                }
                for (_, sid, _, _) in &matched {
                    if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                        rt.mark_stopping();
                    }
                }
                matched
            };

            // Deepest descendants first (post-order).
            subtree.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));

            let mut report = TreeCleanupReport::default();
            for (_depth, sid, canonical_path, reload_lock) in subtree {
                let _ = stop_live_resident_node(
                    &self.shared,
                    &sid,
                    &canonical_path,
                    Some(reload_lock),
                    true,
                    &mut report,
                )
                .await;
            }

            self.shared.turn_settled.notify_waiters();
            Ok(report)
        }

        pub async fn shutdown_descendants_with_cache(
            &self,
            confirmed_paths: &mut HashSet<String>,
            permanent: bool,
        ) -> Result<TreeCleanupReport, SubagentError> {
            let _barrier_scope = if permanent {
                self.shared.fence.close();
                self.shared.shutdown_cancel.cancel();
                {
                    let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.enter_admission_barrier();
                }
                self.shared.fence.wait().await;
                {
                    let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.close_permanently();
                }
                None
            } else {
                let scope = TreeBarrierScope::enter(&self.shared);
                self.shared.fence.cancel_barriers();
                self.shared.fence.wait().await;
                Some(scope)
            };

            let top_subtrees = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                build_descendant_subtree_plans(&state, &self.shared.root_session_id, confirmed_paths)
            };

            let mut report = TreeCleanupReport::default();
            if !top_subtrees.is_empty() {
                let mut join_set = JoinSet::new();
                for plan in top_subtrees {
                    let s = Arc::clone(&self.shared);
                    join_set.spawn(shutdown_subtree_boxed(s, plan));
                }
                while let Some(res) = join_set.join_next().await {
                    match res {
                        Ok(outcome) => {
                            confirmed_paths.extend(outcome.confirmed_paths);
                            merge_report(&mut report, outcome.report);
                        }
                        Err(join_err) => {
                            report
                                .errors
                                .push(("/root".to_string(), format!("cleanup task failed: {join_err}")));
                            if !report.unconfirmed_agent_paths.contains(&"/root".to_string()) {
                                report.unconfirmed_agent_paths.push("/root".to_string());
                            }
                        }
                    }
                }
            }

            // Wait for any in-flight terminal routing (e.g. from running children stopped above).
            self.shared.terminal_tasks.close();
            self.shared.terminal_tasks.wait().await;
            if !permanent && !self.shared.fence.is_permanently_closed() {
                self.shared.terminal_tasks.reopen();
            }

            // If /root still has pending TurnResult/Note envelopes and is idle, flush best-effort.
            let should_flush_root = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .nodes_by_session
                    .get(&self.shared.root_session_id)
                    .is_some_and(|n| n.inbox.has_any_pending() && n.status != AgentStatus::Running)
            };
            if should_flush_root {
                let _ = self
                    .shared
                    .root_ref
                    .drain_agent_inbox(false, None, None, None)
                    .await;
            }

            // Persist all non-root AgentRecordV2 snapshots cleanly (marking interrupted if any were still running).
            let records_to_write: Vec<AgentRecordV2> = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let sids: Vec<String> = state
                    .nodes_by_session
                    .keys()
                    .filter(|sid| *sid != &self.shared.root_session_id)
                    .cloned()
                    .collect();
                let mut out = Vec::with_capacity(sids.len());
                for sid in sids {
                    let is_resident = state.runtimes_by_session.contains_key(&sid);
                    if let Some(node) = state.nodes_by_session.get_mut(&sid) {
                        if !is_resident
                            && matches!(node.status, AgentStatus::PendingInit | AgentStatus::Running)
                        {
                            node.status = AgentStatus::Interrupted;
                        }
                        if node.status != AgentStatus::Shutdown {
                            node.resumable =
                                node.session_path.is_some() && node.reload_failure.is_none();
                        }
                        node.updated_at = utc_now();
                        if let Ok(rec) = node_to_record_v2(node, is_resident) {
                            out.push(rec);
                        }
                    }
                }
                out
            };
            for rec in records_to_write {
                if let Err(err) = self.shared.store.write_record_v2(&rec) {
                    confirmed_paths.remove(&rec.canonical_path);
                    if !report.unconfirmed_agent_paths.contains(&rec.canonical_path) {
                        report.unconfirmed_agent_paths.push(rec.canonical_path.clone());
                    }
                    report.errors.push((rec.canonical_path, err.to_string()));
                }
            }

            self.shared.turn_settled.notify_waiters();
            Ok(report)
        }

        pub async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
            let mut confirmed = HashSet::new();
            self.shutdown_descendants_with_cache(&mut confirmed, false)
                .await
        }

        pub async fn snapshots(&self) -> Result<Vec<AgentSnapshotV2>, SubagentError> {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let mut out: Vec<AgentSnapshotV2> = state
                .nodes_by_session
                .iter()
                .filter(|(sid, node)| {
                    node.is_root()
                        || matches!(
                            state.path_to_session.get(&node.canonical_path),
                            Some(PathEntry::Committed(committed_sid)) if committed_sid == *sid
                        )
                })
                .map(|(sid, node)| {
                    let resident = state.runtimes_by_session.contains_key(sid);
                    node.to_snapshot_v2(resident)
                })
                .collect();
            out.sort_by(|a, b| a.canonical_path.cmp(&b.canonical_path));
            Ok(out)
        }

        pub fn read_transcript(
            &self,
            target_path: &str,
        ) -> Result<Vec<ConversationItem>, SubagentError> {
            let resolved = match AgentPath::root().resolve(target_path) {
                Ok(path) => path,
                Err(PathError::NonPathId) => return Err(SubagentError::NotFound),
                Err(PathError::InvalidPath(detail)) => {
                    return Err(SubagentError::InvalidArguments(detail))
                }
            };
            if resolved.is_root() {
                return Err(SubagentError::InvalidArguments(
                    "cannot read child transcript for /root".into(),
                ));
            }
            let session_path = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(PathEntry::Committed(sid)) = state.path_to_session.get(resolved.as_str())
                else {
                    return Err(SubagentError::NotFound);
                };
                state
                    .nodes_by_session
                    .get(sid)
                    .and_then(|node| node.session_path.clone())
            };
            let Some(path) = session_path else {
                return Err(transcript_unavailable());
            };
            read_transcript_file(self.shared.store.directory(), Path::new(&path))
        }

        pub async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
            let nodes: Vec<(String, String, Option<String>, Option<SessionRef>)> = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                state
                    .nodes_by_session
                    .iter()
                    .filter(|(sid, node)| {
                        node.is_root()
                            || matches!(
                                state.path_to_session.get(&node.canonical_path),
                                Some(PathEntry::Committed(committed_sid)) if committed_sid == *sid
                            )
                    })
                    .map(|(sid, node)| {
                        let sref = if state.runtimes_by_session.contains_key(sid) {
                            handles.get(sid).map(|live| live.session_ref.clone())
                        } else {
                            None
                        };
                        (
                            sid.clone(),
                            node.canonical_path.clone(),
                            node.session_path.clone(),
                            sref,
                        )
                    })
                    .collect()
            };

            let mut all_tasks = Vec::new();
            for (sid, canonical_path, session_path, live_ref) in nodes {
                let mut node_tasks: Option<Vec<TaskRecordSnapshot>> = None;
                if let Some(ref sref) = live_ref {
                    if !sref.command_sender().is_closed() {
                        let (tx, rx) = oneshot::channel();
                        if sref
                            .command_sender()
                            .send(SessionCommand::ListTasks { respond_to: tx })
                            .is_ok()
                        {
                            if let Ok(Ok(Ok(tasks))) =
                                tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx).await
                            {
                                node_tasks = Some(tasks);
                            }
                        }
                    }
                }
                let mut tasks = match node_tasks {
                    Some(tasks) => tasks,
                    None => match session_path {
                        Some(ref path) => TaskLogStore::recover_persisted_tasks(Path::new(path))
                            .map_err(|err| SubagentError::Persistence(err.to_string()))?,
                        None => Vec::new(),
                    },
                };
                for task in &mut tasks {
                    task.owner_session_id = Some(sid.clone());
                    task.owner_agent_path = Some(canonical_path.clone());
                }
                all_tasks.extend(tasks);
            }

            let phase_order = |p: TaskPhase| match p {
                TaskPhase::Starting | TaskPhase::Running => 0u8,
                TaskPhase::Draining => 1,
                TaskPhase::Terminal => 2,
            };
            all_tasks.sort_by(|a, b| {
                phase_order(a.phase)
                    .cmp(&phase_order(b.phase))
                    .then_with(|| a.started_at_ms.cmp(&b.started_at_ms))
                    .then_with(|| a.owner_agent_path.cmp(&b.owner_agent_path))
                    .then_with(|| a.id.cmp(&b.id))
            });
            Ok(all_tasks)
        }

        pub async fn read_tree_task_log_page(
            &self,
            owner_session_id: Option<&str>,
            task_id: &str,
            offset: u64,
            length: usize,
        ) -> Result<TaskLogPage, SubagentError> {
            let target_sid = owner_session_id.unwrap_or(&self.shared.root_session_id);
            let (session_path, reload_lock, live_ref) = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(node) = state.nodes_by_session.get(target_sid) else {
                    return Err(SubagentError::NotFound);
                };
                let committed = node.is_root()
                    || matches!(
                        state.path_to_session.get(&node.canonical_path),
                        Some(PathEntry::Committed(sid)) if sid == target_sid
                    );
                if !committed {
                    return Err(SubagentError::NotFound);
                }
                let sref = if state.runtimes_by_session.contains_key(target_sid) {
                    self.shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(target_sid)
                        .map(|live| live.session_ref.clone())
                } else {
                    None
                };
                (
                    node.session_path.clone(),
                    Arc::clone(&node.reload_lock),
                    sref,
                )
            };

            if let Some(ref sref) = live_ref {
                if !sref.command_sender().is_closed() {
                    let (tx, rx) = oneshot::channel();
                    if sref
                        .command_sender()
                        .send(SessionCommand::ReadTaskLogPage {
                            task_id: task_id.to_string(),
                            offset,
                            length,
                            respond_to: tx,
                        })
                        .is_ok()
                    {
                        match tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx).await {
                            Ok(Ok(Ok(page))) => return Ok(page),
                            Ok(Ok(Err(msg))) => {
                                if !msg.contains("session shut down") {
                                    if msg.to_ascii_lowercase().contains("not found") {
                                        return Err(SubagentError::NotFound);
                                    }
                                    return Err(SubagentError::Persistence(msg));
                                }
                            }
                            Ok(Err(_)) => {}
                            Err(_) => {
                                return Err(SubagentError::Runtime(
                                    "timed out waiting for read_task_log_page receipt".into(),
                                ));
                            }
                        }
                    }
                }
            }

            let Some(path) = session_path else {
                return Err(SubagentError::NotFound);
            };
            let _reload_guard = reload_lock.lock().await;
            let session_path = PathBuf::from(path);
            let sidecar_dir = task_dir_for(&session_path);
            match std::fs::symlink_metadata(&sidecar_dir) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err(SubagentError::Persistence(
                        "task sidecar directory is a symlink or not a directory".into(),
                    ));
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SubagentError::NotFound);
                }
                Err(err) => return Err(SubagentError::Persistence(err.to_string())),
            }
            let recovered = TaskLogStore::recover_persisted_tasks(&session_path)
                .map_err(|err| SubagentError::Persistence(err.to_string()))?;
            if !recovered.iter().any(|t| t.id == task_id) {
                return Err(SubagentError::NotFound);
            }
            let store = TaskLogStore::new_persistent(&session_path, TaskLogConfig::default())
                .map_err(|err| SubagentError::Persistence(err.to_string()))?;
            let page_res = store.read_log_page(task_id, offset, length);
            store.quiesce_for_delete().await;
            match page_res {
                Ok(page) => Ok(page),
                Err(tools::TaskLogError::NotFound(_)) => Err(SubagentError::NotFound),
                Err(tools::TaskLogError::Unavailable) => {
                    Err(SubagentError::Persistence("task log unavailable".into()))
                }
                Err(tools::TaskLogError::Io(err)) => {
                    Err(SubagentError::Persistence(err.to_string()))
                }
            }
        }

        pub async fn kill_tree_task(
            &self,
            owner_session_id: Option<&str>,
            task_id: &str,
        ) -> Result<KillOutcome, SubagentError> {
            let target_sid = owner_session_id.unwrap_or(&self.shared.root_session_id);
            let (session_path, live_ref) = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(node) = state.nodes_by_session.get(target_sid) else {
                    return Err(SubagentError::NotFound);
                };
                let committed = node.is_root()
                    || matches!(
                        state.path_to_session.get(&node.canonical_path),
                        Some(PathEntry::Committed(sid)) if sid == target_sid
                    );
                if !committed {
                    return Err(SubagentError::NotFound);
                }
                let sref = if state.runtimes_by_session.contains_key(target_sid) {
                    self.shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(target_sid)
                        .map(|live| live.session_ref.clone())
                } else {
                    None
                };
                (node.session_path.clone(), sref)
            };

            if let Some(ref sref) = live_ref {
                if !sref.command_sender().is_closed() {
                    let (tx, rx) = oneshot::channel();
                    if sref
                        .command_sender()
                        .send(SessionCommand::KillSessionTask {
                            task_id: task_id.to_string(),
                            respond_to: tx,
                        })
                        .is_ok()
                    {
                        match tokio::time::timeout(Duration::from_secs(15), rx).await {
                            Ok(Ok(Ok(outcome))) => return Ok(outcome),
                            Ok(Ok(Err(msg))) => {
                                if !msg.contains("session shut down") {
                                    return Err(SubagentError::Runtime(msg));
                                }
                            }
                            Ok(Err(_)) => {}
                            Err(_) => {
                                return Err(SubagentError::Runtime(
                                    "timed out waiting for kill_tree_task receipt".into(),
                                ));
                            }
                        }
                    }
                }
            }

            let Some(path) = session_path else {
                return Ok(KillOutcome::NotFound);
            };
            let recovered = TaskLogStore::recover_persisted_tasks(Path::new(&path))
                .map_err(|err| SubagentError::Persistence(err.to_string()))?;
            if recovered.iter().any(|t| t.id == task_id) {
                Ok(KillOutcome::AlreadyExited)
            } else {
                Ok(KillOutcome::NotFound)
            }
        }

        pub async fn evict_lru_victim(
            &self,
            excluded_session_ids: &HashSet<String>,
            cancel: &CancellationToken,
        ) -> Result<bool, SubagentError> {
            let mut excluded = excluded_session_ids.clone();
            let barrier_cancel = self.shared.fence.barrier_token();
            try_evict_one_resident(&self.shared, &mut excluded, cancel, &barrier_cancel).await
        }

        pub async fn route_turn_terminal(
            &self,
            session_id: &str,
            runtime_gen: u64,
            turn_id: &str,
            status: AgentTurnStatus,
            message: Option<String>,
            truncated: bool,
        ) {
            route_turn_terminal_shared(
                &self.shared,
                session_id,
                runtime_gen,
                turn_id,
                status,
                message,
                truncated,
            )
            .await;
        }

        pub fn record_root_status(&self, status: AgentStatus) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let root_id = state.root_session_id().to_string();
            if let Some(node) = state.nodes_by_session.get_mut(&root_id) {
                node.status = status;
            }
            if let Some(rt) = state.runtimes_by_session.get_mut(&root_id) {
                if status == AgentStatus::Running {
                    if rt.active_turn_id.is_none() {
                        rt.active_turn_id = Some("root-active".to_string());
                    }
                } else {
                    rt.active_turn_id = None;
                }
            }
        }

        pub async fn on_host_shutdown_flush(&self) -> Result<TreeCleanupReport, SubagentError> {
            let mut confirmed = HashSet::new();
            self.shutdown_descendants_with_cache(&mut confirmed, true)
                .await
        }

        async fn pause_gate(
            &self,
            phase: SpawnPause,
            cancel: &CancellationToken,
            barrier_cancel: &CancellationToken,
        ) -> Result<(), SubagentError> {
            let gate = self
                .shared
                .test_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let Some(gate) = gate else {
                return Ok(());
            };
            if gate.pause_at != phase {
                return Ok(());
            }
            let release = gate.release.notified();
            tokio::pin!(release);
            release.as_mut().enable();
            gate.entered_count.fetch_add(1, Ordering::SeqCst);
            gate.entered.notify_waiters();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = &mut release => Ok(()),
            }
        }

        async fn park_gate_uninterruptible(&self, phase: SpawnPause) {
            let gate = self
                .shared
                .test_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let Some(gate) = gate else {
                return;
            };
            if gate.pause_at != phase {
                return;
            }
            let release = gate.release.notified();
            tokio::pin!(release);
            release.as_mut().enable();
            gate.entered_count.fetch_add(1, Ordering::SeqCst);
            gate.entered.notify_one();
            release.await;
        }
    }

    async fn park_optional_gate(slot: &Mutex<Option<SpawnTestGate>>) {
        let gate = slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let Some(gate) = gate else {
            return;
        };
        let release = gate.release.notified();
        tokio::pin!(release);
        release.as_mut().enable();
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_waiters();
        release.await;
    }

    struct TreeBarrierScope {
        shared: Arc<SharedTree>,
        fence_guard: Option<FenceBarrierGuard>,
        tree_barrier_held: bool,
    }

    impl TreeBarrierScope {
        fn enter(shared: &Arc<SharedTree>) -> Self {
            let fence_guard = Some(shared.fence.enter_barrier());
            let tree_barrier_held = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.enter_admission_barrier()
            };
            Self {
                shared: Arc::clone(shared),
                fence_guard,
                tree_barrier_held,
            }
        }
    }

    impl Drop for TreeBarrierScope {
        fn drop(&mut self) {
            if self.tree_barrier_held {
                self.tree_barrier_held = false;
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.exit_admission_barrier();
            }
            // Drop fence_guard AFTER TreeState returns to Open so newly admitted ops see Open.
            let _ = self.fence_guard.take();
        }
    }

    fn update_root_status_on_turn_end(
        shared: &Arc<SharedTree>,
        turn_id: &str,
        outcome: &TurnOutcome,
    ) {
        let shutting_down = shared.fence.is_permanently_closed();
        let root_status = match outcome {
            TurnOutcome::Error { message }
                if message == SHUTDOWN_TURN_ERROR && shutting_down =>
            {
                AgentStatus::Interrupted
            }
            other => agent_status_from_turn_outcome(other),
        };
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let root_id = state.root_session_id().to_string();
        if let Some(rt) = state.runtimes_by_session.get_mut(&root_id) {
            if rt.active_turn_id.as_deref() == Some(turn_id) {
                rt.active_turn_id = None;
            }
        }
        if let Some(node) = state.nodes_by_session.get_mut(&root_id) {
            node.status = root_status;
            node.last_turn_id = Some(turn_id.to_string());
        }
    }

    struct SubtreePlan {
        sid: String,
        canonical_path: String,
        reload_lock: Arc<tokio::sync::Mutex<()>>,
        already_confirmed: bool,
        children: Vec<SubtreePlan>,
    }

    struct SubtreeOutcome {
        all_confirmed: bool,
        confirmed_paths: HashSet<String>,
        report: TreeCleanupReport,
    }

    fn build_descendant_subtree_plans(
        state: &TreeState,
        root_sid: &str,
        confirmed_paths: &HashSet<String>,
    ) -> Vec<SubtreePlan> {
        let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();
        let non_root_sids: HashSet<String> = state
            .nodes_by_session
            .keys()
            .filter(|sid| sid.as_str() != root_sid)
            .cloned()
            .collect();

        for sid in &non_root_sids {
            let parent_key = state
                .nodes_by_session
                .get(sid)
                .and_then(|n| n.parent_session_id.as_deref())
                .filter(|pid| non_root_sids.contains(*pid))
                .unwrap_or(root_sid)
                .to_string();
            children_by_parent.entry(parent_key).or_default().push(sid.clone());
        }

        fn build_node(
            state: &TreeState,
            sid: &str,
            children_by_parent: &HashMap<String, Vec<String>>,
            confirmed_paths: &HashSet<String>,
            visited: &mut HashSet<String>,
        ) -> Option<SubtreePlan> {
            if !visited.insert(sid.to_string()) {
                return None;
            }
            let (canonical_path, reload_lock) = {
                let node = state.nodes_by_session.get(sid)?;
                (node.canonical_path.clone(), Arc::clone(&node.reload_lock))
            };
            let is_resident = state.runtimes_by_session.contains_key(sid);
            let already_confirmed = confirmed_paths.contains(&canonical_path) && !is_resident;
            let mut child_sids = children_by_parent.get(sid).cloned().unwrap_or_default();
            child_sids.sort_by(|a, b| {
                let pa = state
                    .nodes_by_session
                    .get(a)
                    .map(|n| n.canonical_path.as_str())
                    .unwrap_or("");
                let pb = state
                    .nodes_by_session
                    .get(b)
                    .map(|n| n.canonical_path.as_str())
                    .unwrap_or("");
                pa.cmp(pb)
            });
            let children = child_sids
                .into_iter()
                .filter_map(|child_sid| {
                    build_node(state, &child_sid, children_by_parent, confirmed_paths, visited)
                })
                .collect();
            Some(SubtreePlan {
                sid: sid.to_string(),
                canonical_path,
                reload_lock,
                already_confirmed,
                children,
            })
        }

        let mut root_children = children_by_parent.get(root_sid).cloned().unwrap_or_default();
        root_children.sort_by(|a, b| {
            let pa = state
                .nodes_by_session
                .get(a)
                .map(|n| n.canonical_path.as_str())
                .unwrap_or("");
            let pb = state
                .nodes_by_session
                .get(b)
                .map(|n| n.canonical_path.as_str())
                .unwrap_or("");
            pa.cmp(pb)
        });
        let mut visited = HashSet::new();
        root_children
            .into_iter()
            .filter_map(|sid| build_node(state, &sid, &children_by_parent, confirmed_paths, &mut visited))
            .collect()
    }

    fn merge_report(dst: &mut TreeCleanupReport, src: TreeCleanupReport) {
        for path in src.unconfirmed_agent_paths {
            if !dst.unconfirmed_agent_paths.contains(&path) {
                dst.unconfirmed_agent_paths.push(path);
            }
        }
        for tid in src.cleanup_unconfirmed_task_ids {
            if !dst.cleanup_unconfirmed_task_ids.contains(&tid) {
                dst.cleanup_unconfirmed_task_ids.push(tid);
            }
        }
        dst.timed_out |= src.timed_out;
        dst.errors.extend(src.errors);
    }

    async fn stop_live_resident_node(
        shared: &Arc<SharedTree>,
        sid: &str,
        canonical_path: &str,
        reload_lock: Option<Arc<tokio::sync::Mutex<()>>>,
        mark_node_shutdown: bool,
        report: &mut TreeCleanupReport,
    ) -> bool {
        let _reload_guard = match reload_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let resident_gate = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                rt.mark_stopping();
                Some((rt.runtime_gen, Arc::clone(&rt.residency_gate)))
            } else {
                None
            }
        };
        let Some((rt_gen, gate)) = resident_gate else {
            if mark_node_shutdown {
                persist_shutdown_node(shared, sid, None, false, canonical_path, report);
            }
            return true;
        };

        let _write_guard = gate.write_owned().await;
        let live_parts = {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            handles
                .get_mut(sid)
                .filter(|live| live.runtime_gen == rt_gen)
                .map(|live| {
                    (
                        live.handle.take(),
                        live.event_stop.clone(),
                        live.event_task.take(),
                    )
                })
        };

        let (stop_failed, handle_for_restore, event_stop, event_task) = match live_parts {
            Some((Some(handle), event_stop, event_task)) => match handle.shutdown_with_report().await
            {
                Ok(cleanup)
                    if cleanup.cleanup_unconfirmed_task_ids.is_empty() && !cleanup.timed_out =>
                {
                    (false, None, Some(event_stop), event_task)
                }
                Ok(cleanup) => {
                    if !report.unconfirmed_agent_paths.contains(&canonical_path.to_string()) {
                        report.unconfirmed_agent_paths.push(canonical_path.to_string());
                    }
                    for tid in cleanup.cleanup_unconfirmed_task_ids {
                        if !report.cleanup_unconfirmed_task_ids.contains(&tid) {
                            report.cleanup_unconfirmed_task_ids.push(tid);
                        }
                    }
                    if cleanup.timed_out {
                        report.timed_out = true;
                    }
                    (true, Some(handle), None, event_task)
                }
                Err(err) => {
                    if !report.unconfirmed_agent_paths.contains(&canonical_path.to_string()) {
                        report.unconfirmed_agent_paths.push(canonical_path.to_string());
                    }
                    report.errors.push((canonical_path.to_string(), err));
                    (true, Some(handle), None, event_task)
                }
            },
            Some((None, event_stop, event_task)) => (false, None, Some(event_stop), event_task),
            None => (false, None, None, None),
        };

        if stop_failed {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(live) = handles.get_mut(sid) {
                if live.runtime_gen == rt_gen {
                    live.handle = handle_for_restore;
                    live.event_task = event_task;
                }
            }
            drop(handles);
            if mark_node_shutdown {
                persist_shutdown_node(shared, sid, Some((rt_gen, true)), true, canonical_path, report);
            } else {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                    if rt.runtime_gen == rt_gen {
                        rt.mark_stop_failed();
                    }
                }
            }
            false
        } else {
            if let Some(stop) = event_stop {
                stop.cancel();
            }
            if let Some(task) = event_task {
                let _ = task.await;
            }
            shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(sid);
            if mark_node_shutdown {
                persist_shutdown_node(shared, sid, Some((rt_gen, false)), false, canonical_path, report);
            } else {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if state
                    .runtimes_by_session
                    .get(sid)
                    .is_some_and(|rt| rt.runtime_gen == rt_gen)
                {
                    state.unload_runtime(sid);
                }
            }
            true
        }
    }

    fn shutdown_subtree_boxed(
        shared: Arc<SharedTree>,
        plan: SubtreePlan,
    ) -> Pin<Box<dyn Future<Output = SubtreeOutcome> + Send>> {
        Box::pin(async move {
            let mut report = TreeCleanupReport::default();
            let mut newly_confirmed = HashSet::new();
            let mut all_children_confirmed = true;

            if !plan.children.is_empty() {
                let mut join_set = JoinSet::new();
                for child in plan.children {
                    let s = Arc::clone(&shared);
                    join_set.spawn(shutdown_subtree_boxed(s, child));
                }
                while let Some(res) = join_set.join_next().await {
                    match res {
                        Ok(outcome) => {
                            if !outcome.all_confirmed {
                                all_children_confirmed = false;
                            }
                            newly_confirmed.extend(outcome.confirmed_paths);
                            merge_report(&mut report, outcome.report);
                        }
                        Err(join_err) => {
                            all_children_confirmed = false;
                            report
                                .errors
                                .push((plan.canonical_path.clone(), format!("child cleanup task failed: {join_err}")));
                        }
                    }
                }
            }

            if !all_children_confirmed {
                if !report.unconfirmed_agent_paths.contains(&plan.canonical_path) {
                    report.unconfirmed_agent_paths.push(plan.canonical_path);
                }
                return SubtreeOutcome {
                    all_confirmed: false,
                    confirmed_paths: newly_confirmed,
                    report,
                };
            }

            if plan.already_confirmed {
                let has_live = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&plan.sid)
                    .is_some_and(|live| live.handle.is_some());
                if !has_live {
                    newly_confirmed.insert(plan.canonical_path);
                    return SubtreeOutcome {
                        all_confirmed: true,
                        confirmed_paths: newly_confirmed,
                        report,
                    };
                }
            }

            let ok = stop_live_resident_node(
                &shared,
                &plan.sid,
                &plan.canonical_path,
                Some(plan.reload_lock),
                false,
                &mut report,
            )
            .await;
            if ok {
                newly_confirmed.insert(plan.canonical_path);
            }
            SubtreeOutcome {
                all_confirmed: ok,
                confirmed_paths: newly_confirmed,
                report,
            }
        })
    }

    fn persist_shutdown_node(
        shared: &Arc<SharedTree>,
        sid: &str,
        runtime_update: Option<(u64, bool)>,
        resident: bool,
        canonical_path: &str,
        report: &mut TreeCleanupReport,
    ) {
        let rec = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((rt_gen, mark_failed)) = runtime_update {
                if mark_failed {
                    if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                        if rt.runtime_gen == rt_gen {
                            rt.mark_stop_failed();
                        }
                    }
                } else if state
                    .runtimes_by_session
                    .get(sid)
                    .is_some_and(|rt| rt.runtime_gen == rt_gen)
                {
                    state.unload_runtime(sid);
                }
            }
            state.nodes_by_session.get_mut(sid).and_then(|node| {
                node.status = AgentStatus::Shutdown;
                node.resumable = false;
                node.inbox.clear_pending_followups();
                node.updated_at = utc_now();
                node_to_record_v2(node, resident).ok()
            })
        };
        if let Some(rec) = rec {
            if let Err(err) = shared.store.write_record_v2(&rec) {
                report
                    .errors
                    .push((canonical_path.to_string(), err.to_string()));
            }
        }
    }

    async fn finish_noop_interrupt(
        pin: OwnedRwLockReadGuard<()>,
        taint_guard: ProvisionalTaintGuard,
        op_guard: OpGuard,
        previous_status: AgentStatus,
    ) -> Result<AgentInterruptResult, SubagentError> {
        drop(pin);
        let _ = taint_guard.rollback_pre_accept().await;
        let result = AgentInterruptResult { previous_status };
        op_guard.finish_ephemeral_ok(CachedOpResult::Interrupt(result.clone()));
        Ok(result)
    }

    async fn reserve_residency_slot_with_eviction(
        shared: &Arc<SharedTree>,
        excluded_seed: &HashSet<String>,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<ResidencySlotGuard, SubagentError> {
        let mut excluded = excluded_seed.clone();
        loop {
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            if barrier_cancel.is_cancelled() {
                return Err(SubagentError::ShuttingDown);
            }
            {
                let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                if let Some(slot) = state.try_reserve_residency_slot() {
                    return Ok(slot);
                }
            }
            if !try_evict_one_resident(shared, &mut excluded, cancel, barrier_cancel).await? {
                return Err(SubagentError::CapacityExceeded);
            }
        }
    }

    async fn try_evict_one_resident(
        shared: &Arc<SharedTree>,
        excluded: &mut HashSet<String>,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<bool, SubagentError> {
        loop {
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            if barrier_cancel.is_cancelled() {
                return Err(SubagentError::ShuttingDown);
            }
            // Snapshot running-bash status before taking TreeState lock.
            let bash_active: HashSet<String> = {
                let handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .iter()
                    .filter(|(_, live)| !live.session_ref.running_tasks().is_empty())
                    .map(|(sid, _)| sid.clone())
                    .collect()
            };

            let picked = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let candidates =
                    state.eviction_candidates(excluded, &|sid| bash_active.contains(sid));
                let mut found = None;
                for cand in candidates {
                    let Some(node) = state.nodes_by_session.get(&cand.session_id) else {
                        continue;
                    };
                    let reload_lock = Arc::clone(&node.reload_lock);
                    let Ok(reload_guard) = reload_lock.try_lock_owned() else {
                        // Busy reloading/evicting; skip without blocking.
                        continue;
                    };
                    let Some(rt) = state.runtimes_by_session.get(&cand.session_id) else {
                        continue;
                    };
                    let Ok(write_guard) = Arc::clone(&rt.residency_gate).try_write_owned() else {
                        // Runtime pinned by an active send/drain/route; skip without blocking.
                        continue;
                    };
                    let runtime_gen = rt.runtime_gen;
                    found = Some((cand.session_id, runtime_gen, reload_guard, write_guard));
                    break;
                }
                if let Some((ref victim_sid, runtime_gen, _, _)) = found {
                    if let Some(rt) = state.runtimes_by_session.get_mut(victim_sid) {
                        rt.mark_stopping();
                    }
                    let fence_token = match shared.fence.admit_start() {
                        Ok(token) => token,
                        Err(err) => {
                            if let Some(rt) = state.runtimes_by_session.get_mut(victim_sid) {
                                if rt.runtime_gen == runtime_gen {
                                    rt.stopping = false;
                                }
                            }
                            return Err(err);
                        }
                    };
                    found.map(|(sid, gen, rg, wg)| (sid, gen, rg, wg, fence_token))
                } else {
                    None
                }
            };

            let Some((victim_sid, victim_gen, reload_guard, write_guard, fence_token)) = picked
            else {
                return Ok(false);
            };

            let victim_live = {
                let mut handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get_mut(&victim_sid)
                    .filter(|live| live.runtime_gen == victim_gen)
                    .and_then(|live| {
                        live.handle
                            .take()
                            .map(|h| (h, live.event_stop.clone(), live.event_task.take()))
                    })
            };

            let Some((victim_handle, event_stop, event_task)) = victim_live else {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(rt) = state.runtimes_by_session.get_mut(&victim_sid) {
                    if rt.runtime_gen == victim_gen {
                        rt.stopping = false;
                    }
                }
                excluded.insert(victim_sid);
                continue;
            };

            let (tx, rx) = oneshot::channel();
            let shared_task = Arc::clone(shared);
            let victim_sid_task = victim_sid.clone();
            // Detached task holds fence_token + reload_guard + write_guard so caller cancellation
            // never leaves a half-stopped victim or allows replacement before shutdown confirms!
            tokio::spawn(async move {
                let _token = fence_token;
                let _reload_guard = reload_guard;
                let _write_guard = write_guard;

                let shutdown_res = victim_handle.shutdown_with_report().await;
                let cleanup_ok = match shutdown_res {
                    Ok(report) => {
                        if !report.cleanup_unconfirmed_task_ids.is_empty() || report.timed_out {
                            Err(format!(
                                "eviction cleanup unconfirmed for '{victim_sid_task}'"
                            ))
                        } else {
                            Ok(())
                        }
                    }
                    Err(msg) => Err(msg),
                };

                match cleanup_ok {
                    Ok(()) => {
                        event_stop.cancel();
                        if let Some(task) = event_task {
                            let _ = task.await;
                        }
                        shared_task
                            .live_handles
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&victim_sid_task);
                        let rec = {
                            let mut state =
                                shared_task.tree.lock().unwrap_or_else(|p| p.into_inner());
                            if state
                                .runtimes_by_session
                                .get(&victim_sid_task)
                                .is_some_and(|rt| rt.runtime_gen == victim_gen)
                            {
                                state.unload_runtime(&victim_sid_task);
                            }
                            if let Some(node) = state.nodes_by_session.get_mut(&victim_sid_task) {
                                if node.status != AgentStatus::Shutdown {
                                    node.resumable =
                                        node.session_path.is_some() && node.reload_failure.is_none();
                                }
                                node.updated_at = utc_now();
                                node_to_record_v2(node, false).ok()
                            } else {
                                None
                            }
                        };
                        if let Some(rec) = rec {
                            let _ = shared_task.store.write_record_v2(&rec);
                        }
                        shared_task.turn_settled.notify_waiters();
                        let _ = tx.send(Ok(()));
                    }
                    Err(msg) => {
                        // Retain slot and mark stop_failed so replacement cannot proceed until resolved.
                        {
                            let mut handles = shared_task
                                .live_handles
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            if let Some(live) = handles.get_mut(&victim_sid_task) {
                                if live.runtime_gen == victim_gen {
                                    live.handle = Some(victim_handle);
                                    live.event_task = event_task;
                                }
                            }
                        }
                        {
                            let mut state =
                                shared_task.tree.lock().unwrap_or_else(|p| p.into_inner());
                            if let Some(rt) = state.runtimes_by_session.get_mut(&victim_sid_task) {
                                if rt.runtime_gen == victim_gen {
                                    rt.mark_stop_failed();
                                }
                            }
                        }
                        let _ = tx.send(Err(SubagentError::Runtime(msg)));
                    }
                }
            });

            return tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                res = rx => match res {
                    Ok(Ok(())) => Ok(true),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(SubagentError::Runtime("eviction task dropped".into())),
                }
            };
        }
    }

    async fn route_turn_terminal_shared(
        shared: &Arc<SharedTree>,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        status: AgentTurnStatus,
        message: Option<String>,
        truncated: bool,
    ) {
        let raw_text = message.unwrap_or_default();
        let (bounded_body, capped) = cap_notice(&raw_text);
        let final_truncated = truncated || capped;

        let (
            disposition,
            sender_path,
            sender_record,
        ) = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let disp = state.record_turn_terminal(
                session_id,
                runtime_gen,
                turn_id,
                status,
                Some(bounded_body.clone()),
                final_truncated,
            );
            let TerminalDisposition::Deliver {
                parent_session_id,
                initiator_session_id,
                agent_status,
                superseded_or_retired,
            } = disp
            else {
                return;
            };

            shared.turn_settled.notify_waiters();
            let resident = state.runtimes_by_session.contains_key(session_id);
            let (sender_path, sender_record) = match state.nodes_by_session.get_mut(session_id) {
                Some(node) => {
                    let spath = node.canonical_path.clone();
                    let rec = if !superseded_or_retired
                        && !node.is_root()
                        && node.status != AgentStatus::Shutdown
                    {
                        node.resumable =
                            node.session_path.is_some() && node.reload_failure.is_none();
                        node.updated_at = utc_now();
                        node_to_record_v2(node, resident).ok()
                    } else {
                        None
                    };
                    (spath, rec)
                }
                None => return,
            };
            (
                (
                    parent_session_id,
                    initiator_session_id,
                    agent_status,
                    superseded_or_retired,
                ),
                sender_path,
                sender_record,
            )
        };

        let (parent_session_id, initiator_session_id, agent_status, _superseded_or_retired) =
            disposition;

        if let Some(rec) = sender_record {
            let _ = shared.store.write_record_v2(&rec);
        }

        let summary_label = format!("turn {} ({})", turn_id, status_label(agent_status));

        // Deliver TurnResult body to direct parent (if present).
        if let Some(ref parent_id) = parent_session_id {
            let (parent_pin, parent_gen, parent_idle_flush, undelivered_reason) = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let closed = state.admission_mode() == AdmissionMode::Closed;
                let parent_resident = state.runtimes_by_session.contains_key(parent_id);
                let accept_err: Option<&'static str> = match state.nodes_by_session.get(parent_id) {
                    None => Some("parent node not found"),
                    Some(pnode) if pnode.status == AgentStatus::Shutdown => {
                        Some("parent node is shut down")
                    }
                    Some(pnode)
                        if !pnode.is_root() && !parent_resident && !pnode.resumable =>
                    {
                        Some("parent node is not resumable")
                    }
                    Some(_) if closed => Some("agent tree is closed"),
                    Some(_) => None,
                };

                if let Some(reason) = accept_err {
                    let sender_resident = state.runtimes_by_session.contains_key(session_id);
                    let rec = state.nodes_by_session.get_mut(session_id).and_then(|snode| {
                        snode.undelivered_result_reason = Some(reason.to_string());
                        if !snode.is_root() && snode.status != AgentStatus::Shutdown {
                            node_to_record_v2(snode, sender_resident).ok()
                        } else {
                            None
                        }
                    });
                    (None, None, false, rec)
                } else {
                    let parent_pin = state
                        .runtimes_by_session
                        .get(parent_id)
                        .and_then(|rt| rt.try_pin_residency());
                    let parent_gen = state
                        .runtimes_by_session
                        .get(parent_id)
                        .map(|rt| rt.runtime_gen);
                    let parent_idle = parent_pin.is_some()
                        && state
                            .runtimes_by_session
                            .get(parent_id)
                            .is_some_and(|rt| rt.active_turn_id.is_none() && !rt.stopping)
                        && state
                            .nodes_by_session
                            .get(parent_id)
                            .is_some_and(|pnode| pnode.status != AgentStatus::Running);

                    let msg_id = format!("turn-result:{session_id}:{turn_id}");
                    let draft = AgentMessageDraft {
                        message_id: msg_id.clone(),
                        sender_session_id: session_id.to_string(),
                        sender_path: sender_path.clone(),
                        recipient_session_id: parent_id.clone(),
                        recipient_path: state
                            .nodes_by_session
                            .get(parent_id)
                            .map(|n| n.canonical_path.clone())
                            .unwrap_or_default(),
                        kind: AgentMessageKind::TurnResult,
                        turn_id: Some(turn_id.to_string()),
                        status: Some(status),
                        body: bounded_body,
                        truncated: final_truncated,
                    };
                    if let Some(pnode) = state.nodes_by_session.get_mut(parent_id) {
                        let inbox_seq = pnode.inbox.enqueue(draft, DeliveryTiming::Note);
                        pnode.activity_log.push(
                            Some(inbox_seq),
                            Some(msg_id),
                            sender_path.clone(),
                            AgentMessageKind::TurnResult,
                            Some(turn_id.to_string()),
                            summary_label.clone(),
                        );
                    }
                    (parent_pin, parent_gen, parent_idle, None)
                }
            };

            if let Some(rec) = undelivered_reason {
                let _ = shared.store.write_record_v2(&rec);
            } else if parent_idle_flush {
                let parent_ref = {
                    let handles = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    handles
                        .get(parent_id)
                        .filter(|live| Some(live.runtime_gen) == parent_gen)
                        .map(|live| live.session_ref.clone())
                };
                if let Some(pref) = parent_ref {
                    if let Err(msg) = pref.drain_agent_inbox(false, None, None, None).await {
                        if msg.contains("session actor closed") && parent_id != &shared.root_session_id
                        {
                            drop(parent_pin);
                            if let Some(pgen) = parent_gen {
                                purge_dead_child_runtime(shared, parent_id, pgen);
                            }
                        }
                    }
                }
            } else {
                drop(parent_pin);
            }
        }

        // Post summary-only activity to initiating sibling when distinct from direct parent.
        if let Some(init_id) = initiator_session_id {
            if Some(&init_id) != parent_session_id.as_ref() {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(init_node) = state.nodes_by_session.get_mut(&init_id) {
                    if init_node.status != AgentStatus::Shutdown {
                        init_node.activity_log.push(
                            None,
                            None,
                            sender_path,
                            AgentMessageKind::TurnResult,
                            Some(turn_id.to_string()),
                            summary_label,
                        );
                    }
                }
            }
        }
    }

    fn spawn_child_event_task(
        shared: Arc<SharedTree>,
        session_id: String,
        runtime_gen: u64,
        mut events: SessionEventReceiver,
        partial_text: Arc<Mutex<String>>,
        stop: CancellationToken,
        event_done: Arc<Notify>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        while let Ok(ev) = events.try_recv() {
                            handle_child_event(
                                &shared,
                                &session_id,
                                runtime_gen,
                                &partial_text,
                                &event_done,
                                ev,
                            )
                            .await;
                        }
                        event_done.notify_waiters();
                        return;
                    }
                    ev = events.recv() => match ev {
                        Some(ev) => {
                            handle_child_event(
                                &shared,
                                &session_id,
                                runtime_gen,
                                &partial_text,
                                &event_done,
                                ev,
                            )
                            .await;
                        }
                        None => {
                            event_done.notify_waiters();
                            return;
                        }
                    }
                }
            }
        })
    }

    async fn handle_child_event(
        shared: &Arc<SharedTree>,
        session_id: &str,
        runtime_gen: u64,
        partial_text: &Arc<Mutex<String>>,
        event_done: &Arc<Notify>,
        event: SessionEvent,
    ) {
        match event {
            SessionEvent::PromptStarted { .. } => {
                partial_text
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
            }
            SessionEvent::TextDelta { text } => {
                partial_text
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push_str(&text);
            }
            SessionEvent::TurnEnded { prompt_id, outcome } => {
                let partial = {
                    let mut p = partial_text.lock().unwrap_or_else(|p| p.into_inner());
                    std::mem::take(&mut *p)
                };
                event_done.notify_waiters();
                let stopping_or_closed = {
                    let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.admission_mode() != AdmissionMode::Open
                        || shared.fence.is_closed()
                        || state
                            .runtimes_by_session
                            .get(session_id)
                            .is_some_and(|rt| rt.stopping)
                };
                let (turn_status, raw_body) =
                    turn_status_and_body_from_outcome(&outcome, &partial, stopping_or_closed);
                route_turn_terminal_shared(
                    shared,
                    session_id,
                    runtime_gen,
                    &prompt_id,
                    turn_status,
                    raw_body,
                    false,
                )
                .await;
            }
            _ => {}
        }
    }

    fn purge_dead_child_runtime(shared: &Arc<SharedTree>, session_id: &str, expected_gen: u64) {
        if session_id == shared.root_session_id {
            return;
        }
        {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if handles
                .get(session_id)
                .is_some_and(|live| live.runtime_gen == expected_gen)
            {
                if let Some(live) = handles.remove(session_id) {
                    live.event_stop.cancel();
                    if let Some(task) = live.event_task {
                        task.abort();
                    }
                }
            }
        }
        let rec = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let matches_gen = state
                .runtimes_by_session
                .get(session_id)
                .is_some_and(|rt| rt.runtime_gen == expected_gen);
            if matches_gen {
                state.unload_runtime(session_id);
            }
            if let Some(node) = state.nodes_by_session.get_mut(session_id) {
                node.status = AgentStatus::Errored;
                if node.reload_failure.is_none() {
                    node.resumable = node.session_path.is_some();
                }
                node.updated_at = utc_now();
                node_to_record_v2(node, false).ok()
            } else {
                None
            }
        };
        if let Some(rec) = rec {
            let _ = shared.store.write_record_v2(&rec);
        }
    }

    fn mark_reload_failed(
        shared: &Arc<SharedTree>,
        session_id: &str,
        reload_err: ReloadConfigError,
    ) {
        let rec = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let resident = state.runtimes_by_session.contains_key(session_id);
            let Some(node) = state.nodes_by_session.get_mut(session_id) else {
                return;
            };
            node.resumable = false;
            node.reload_failure = Some(reload_err);
            node.updated_at = utc_now();
            node_to_record_v2(node, resident).ok()
        };
        if let Some(rec) = rec {
            let _ = shared.store.write_record_v2(&rec);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_accepted_send_activity(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        inbox_seq: u64,
        message_id: &str,
        sender_path: &str,
        kind: AgentMessageKind,
        turn_id: Option<String>,
        summary: &'static str,
    ) {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
            node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
            let early_sampled = node.sampled_before_push.remove(message_id);
            node.activity_log.push(
                Some(inbox_seq),
                Some(message_id.to_string()),
                sender_path,
                kind,
                turn_id,
                summary,
            );
            if early_sampled {
                node.activity_log
                    .mark_delivered_seen_for_messages(&[message_id.to_string()]);
            }
        }
    }

    async fn is_inbox_seq_still_pending(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        expected_gen: Option<u64>,
        inbox_seq: u64,
    ) -> bool {
        #[cfg(test)]
        park_optional_gate(&shared.pending_check_gate).await;

        let drain_lock = {
            let handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            handles
                .get(target_sid)
                .filter(|live| expected_gen.is_none_or(|g| live.runtime_gen == g))
                .map(|live| Arc::clone(&live.drain_lock))
        };
        let _guard = match drain_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state
            .nodes_by_session
            .get(target_sid)
            .is_some_and(|node| {
                node.inbox
                    .pending_envelopes()
                    .iter()
                    .any(|e| e.seq == inbox_seq)
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn rollback_or_handoff_idle_send(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        runtime_gen: u64,
        turn_id: &str,
        prev_status: AgentStatus,
        inbox_seq: u64,
        message_id: &str,
        allow_handoff: bool,
    ) -> Option<NextAgentTurn> {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
            node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
            node.sampled_before_push.remove(message_id);
            node.inbox.commit_delivered(&[inbox_seq]);
        }
        state.rollback_or_handoff_unstarted_turn(
            target_sid,
            runtime_gen,
            turn_id,
            prev_status,
            allow_handoff,
        )
    }

    async fn dispatch_handoff_wake(
        shared: Arc<SharedTree>,
        pin: Option<OwnedRwLockReadGuard<()>>,
        target_sid: String,
        runtime_gen: u64,
        prev_status: AgentStatus,
        next_turn: NextAgentTurn,
    ) {
        let target_ref = {
            let handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            handles
                .get(&target_sid)
                .filter(|live| {
                    live.runtime_gen == runtime_gen || target_sid == shared.root_session_id
                })
                .map(|live| live.session_ref.clone())
        };
        let Some(target_ref) = target_ref else {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state.rollback_unstarted_turn(
                &target_sid,
                runtime_gen,
                &next_turn.turn_id,
                prev_status,
            );
            drop(pin);
            return;
        };

        let (accept_tx, mut accept_rx) = oneshot::channel();
        if target_ref
            .command_sender()
            .send(SessionCommand::DrainAgentInbox {
                wake_if_idle: true,
                turn_id: Some(next_turn.turn_id.clone()),
                origin_message_id: next_turn.origin_message_id.clone(),
                execution_permit: next_turn
                    .execution_permit
                    .as_ref()
                    .map(|p| Arc::clone(p) as Arc<dyn Any + Send + Sync>),
                accept: accept_tx,
            })
            .is_err()
        {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state.rollback_unstarted_turn(
                &target_sid,
                runtime_gen,
                &next_turn.turn_id,
                prev_status,
            );
            drop(state);
            drop(pin);
            drop(next_turn.execution_permit);
            purge_dead_child_runtime(&shared, &target_sid, runtime_gen);
            return;
        }

        match tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, &mut accept_rx).await {
            Ok(Ok(Ok(_))) => {
                // Target accepted the replacement wake turn; permit lives in RunningTurn/QueuedPrompt.
            }
            Ok(Err(_)) => {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.rollback_unstarted_turn(
                    &target_sid,
                    runtime_gen,
                    &next_turn.turn_id,
                    prev_status,
                );
                drop(state);
                drop(pin);
                drop(next_turn.execution_permit);
                purge_dead_child_runtime(&shared, &target_sid, runtime_gen);
            }
            Ok(Ok(Err(_msg))) => {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.rollback_unstarted_turn(
                    &target_sid,
                    runtime_gen,
                    &next_turn.turn_id,
                    prev_status,
                );
            }
            Err(_) => {
                if check_cancelled_accept(&mut accept_rx).is_none() {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.rollback_unstarted_turn(
                        &target_sid,
                        runtime_gen,
                        &next_turn.turn_id,
                        prev_status,
                    );
                }
            }
        }
    }

    fn rollback_uncommitted_idle_note(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        inbox_seq: u64,
        message_id: &str,
    ) {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
            node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
            node.sampled_before_push.remove(message_id);
            node.inbox.commit_delivered(&[inbox_seq]);
        }
    }

    fn check_cancelled_accept(
        accept_rx: &mut oneshot::Receiver<Result<String, String>>,
    ) -> Option<String> {
        accept_rx.close();
        match accept_rx.try_recv() {
            Ok(Ok(admitted)) => Some(admitted),
            _ => None,
        }
    }

    fn ensure_open(state: &TreeState) -> Result<(), SubagentError> {
        match state.admission_mode() {
            AdmissionMode::Open => Ok(()),
            AdmissionMode::Barrier | AdmissionMode::Closed => Err(SubagentError::ShuttingDown),
        }
    }

    fn validate_message_text(message: &str) -> Result<(), SubagentError> {
        if message.trim().is_empty() {
            return Err(SubagentError::InvalidArguments(
                "message must not be blank".into(),
            ));
        }
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(SubagentError::InvalidArguments(format!(
                "message exceeds {} bytes",
                MAX_MESSAGE_BYTES
            )));
        }
        Ok(())
    }

    fn validate_call_id(call_id: &str) -> Result<(), SubagentError> {
        if call_id.trim().is_empty() {
            return Err(SubagentError::InvalidArguments(
                "missing runtime tool call_id".into(),
            ));
        }
        Ok(())
    }

    fn validate_non_root_send_eligible(
        state: &TreeState,
        node: &TreeNode,
    ) -> Result<(), SubagentError> {
        if node.status == AgentStatus::Shutdown {
            return Err(SubagentError::NotResumable(
                "agent identity has been shut down".into(),
            ));
        }
        let resident = state.runtimes_by_session.get(&node.session_id);
        match resident {
            Some(rt) => {
                if rt.stopping {
                    return Err(SubagentError::ShuttingDown);
                }
                Ok(())
            }
            None => {
                if !node.resumable {
                    let reason = node
                        .reload_failure
                        .map(|e| e.as_str().to_string())
                        .unwrap_or_else(|| "agent is not resumable".to_string());
                    return Err(SubagentError::NotResumable(reason));
                }
                Ok(())
            }
        }
    }

    fn resolve_caller_origin(
        shared: &Arc<SharedTree>,
        caller_session_id: &str,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
        taint_session: Option<&Arc<CallerTaintSession>>,
    ) -> CallerTurnOrigin {
        let fallback_is_user = caller_session_id == shared.root_session_id;
        if let Some(session) = taint_session {
            return session.origin_for_call(caller_turn_id, caller_call_id, fallback_is_user);
        }
        if fallback_is_user {
            CallerTurnOrigin::UserTurn {
                session_id: caller_session_id.to_string(),
                turn_id: caller_turn_id.unwrap_or_default().to_string(),
                tool_call_id: caller_call_id.to_string(),
            }
        } else {
            CallerTurnOrigin::AgentWake {
                session_id: caller_session_id.to_string(),
                turn_id: caller_turn_id.unwrap_or_default().to_string(),
                tool_call_id: caller_call_id.to_string(),
            }
        }
    }

    fn turn_status_and_body_from_outcome(
        outcome: &TurnOutcome,
        partial: &str,
        stopping_or_closed: bool,
    ) -> (AgentTurnStatus, Option<String>) {
        match outcome {
            TurnOutcome::Completed { final_text } => {
                (AgentTurnStatus::Completed, Some(final_text.clone()))
            }
            TurnOutcome::Empty => (AgentTurnStatus::Completed, Some(String::new())),
            TurnOutcome::Cancelled => {
                let body = if partial.is_empty() {
                    super::CANCELLED_BODY.to_string()
                } else {
                    partial.to_string()
                };
                (AgentTurnStatus::Interrupted, Some(body))
            }
            TurnOutcome::Error { message }
                if message == SHUTDOWN_TURN_ERROR && stopping_or_closed =>
            {
                (AgentTurnStatus::Interrupted, Some(message.clone()))
            }
            TurnOutcome::Error { message } => (AgentTurnStatus::Errored, Some(message.clone())),
            TurnOutcome::MaxTurnsReached { limit } => (
                AgentTurnStatus::Errored,
                Some(format!("The turn reached the maximum of {limit} steps.")),
            ),
            TurnOutcome::StationarityEnded => (
                AgentTurnStatus::Errored,
                Some("The turn ended after repeated identical steps.".to_string()),
            ),
            TurnOutcome::Steered { .. } => (AgentTurnStatus::Interrupted, None),
        }
    }

    fn status_label(status: AgentStatus) -> &'static str {
        match status {
            AgentStatus::PendingInit => "pending_init",
            AgentStatus::Running => "running",
            AgentStatus::Completed => "completed",
            AgentStatus::Errored => "errored",
            AgentStatus::Interrupted => "interrupted",
            AgentStatus::Shutdown => "shutdown",
        }
    }

    fn format_wait_message(clamped: bool, effective_ms: u64, body: String) -> String {
        if clamped {
            let prefix = format!("Wait timeout clamped to minimum {effective_ms} ms.");
            if body.trim().is_empty() {
                prefix
            } else {
                format!("{prefix} {body}")
            }
        } else {
            body
        }
    }

    fn format_activity_summary(events: &[ActivityEvent]) -> String {
        events
            .iter()
            .map(|ev| {
                let kind = match ev.kind {
                    AgentMessageKind::Message => "message",
                    AgentMessageKind::Followup => "followup",
                    AgentMessageKind::TurnResult => "turn_result",
                };
                format!("[{} {}] {}", ev.sender_path, kind, ev.summary)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn node_to_record_v2(node: &TreeNode, resident: bool) -> Result<AgentRecordV2, SubagentError> {
        let parent_session_id = node.parent_session_id.clone().ok_or_else(|| {
            SubagentError::Persistence("cannot persist root node as AgentRecordV2".into())
        })?;
        let creation_config = node.creation_config.clone().ok_or_else(|| {
            SubagentError::Persistence("missing creation_config on child node".into())
        })?;
        let snapshot = node.to_snapshot_v2(resident);
        Ok(AgentRecordV2 {
            version: AGENT_RECORD_V2_VERSION,
            root_session_id: node.root_session_id.clone(),
            session_id: node.session_id.clone(),
            parent_session_id,
            canonical_path: node.canonical_path.clone(),
            task_name: node.task_name.clone(),
            role_name: node.role_name.clone(),
            fork_turns: node.fork_turns,
            last_turn_id: node.last_turn_id.clone(),
            turn_effects: Vec::new(),
            status: node.status,
            resumable: node.resumable,
            reload_failure: node.reload_failure,
            creation_config,
            snapshot,
            created_at: node.created_at.clone(),
            updated_at: node.updated_at.clone(),
            last_used_seq: node.last_used_seq,
        })
    }
}
