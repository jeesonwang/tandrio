#[path = "manager_test_observer.rs"]
mod test_observer;
pub use test_observer::{
    observe_managers_for_test, ManagerTestAccess, ManagerTestObserver, StopDiagnosticTestWatch,
};

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use protocol::{ConversationItem, SubagentNoticeDraft, SubagentNoticeStatus};
use tokio::sync::{oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    FileOpLock, PermissionHandle, SubagentControl, SubagentDelivery, SubagentError,
    SubagentInterruptResult, SubagentListResult, SubagentListRow, SubagentSnapshot,
    SubagentSpawnResult, SubagentStatus, SubagentUpdate, SubagentWaitResult,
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
    #[allow(dead_code)]
    permission: Arc<dyn PermissionHandle>,
    #[allow(dead_code)]
    file_lock: FileOpLock,
    events: WeakSessionEventSender,
    #[allow(dead_code)]
    parent_path: PathBuf,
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
            if record.history_only
                && (record.resident
                    || record.reloadable
                    || record.snapshot.resident
                    || record.snapshot.reloadable
                    || matches!(
                        record.snapshot.status,
                        SubagentStatus::Pending | SubagentStatus::Running
                    ))
            {
                return Err(SubagentError::Persistence(
                    "historical child cannot be executable".into(),
                ));
            }
            if !record.history_only
                && record.snapshot.status != SubagentStatus::Pending
                && !uncommitted_tombstone
                && record.snapshot.session_path.is_none()
            {
                return Err(SubagentError::Persistence(
                    "subagent metadata is missing its session path".into(),
                ));
            }
            if record.history_only && record.snapshot.session_path.is_some() {
                checked_child_path(&parent_path, &record).map_err(SubagentError::Persistence)?;
            }
            records.push(record);
        }
        for record in &mut records {
            normalize_recovered(record, resolver).await;
            record.resident = false;
            record.snapshot.resident = false;
            if !record.history_only {
                store.write_record(record)?;
            }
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
    notice_submission_owner: Mutex<crate::EventRetainedOwner>,
    /// Segment whose task line the row shows. Not persisted. `None` until an accept.
    shown_segment: Mutex<Option<String>>,
    /// Only this segment may update tool activity. `None` means closed.
    tools_from: Mutex<Option<String>>,
    /// Latest `PromptStarted` id, including one that arrived before it was shown.
    last_started: Mutex<Option<String>>,
    terminal_seq: AtomicU64,
    status_notify: Notify,
    presentation: Arc<crate::session::PresentationCache>,
}

impl ChildView {
    fn new(admission: Arc<AdmissionMirror>) -> Self {
        Self {
            admission,
            transition: Mutex::new(()),
            live_status: Mutex::new(None),
            live_submission: Mutex::new(None),
            notice_submission_owner: Mutex::new(crate::EventRetainedOwner::default()),
            shown_segment: Mutex::new(None),
            tools_from: Mutex::new(None),
            last_started: Mutex::new(None),
            terminal_seq: AtomicU64::new(0),
            status_notify: Notify::new(),
            presentation: Arc::new(Mutex::new(None)),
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
        *self
            .notice_submission_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = crate::EventRetainedOwner::default();
    }

    fn set_notice_submission(&self, submission: PaidNoticeText) {
        let PaidNoticeText { text, owner } = submission;
        let mut live = self
            .live_submission
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *live = Some(text);
        *self
            .notice_submission_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = owner;
    }
}

struct StopDiagnostic {
    error: tools::OwnedSubagentError,
    acknowledged: AtomicBool,
    previous: Mutex<Option<Arc<StopDiagnostic>>>,
    _storage: OnceLock<protocol::ContentReservation>,
}
struct StopOutcome {
    // Published exactly once by this actual stop worker. A later retry owns a
    // different outcome while old callers retain their original source.
    result: OnceLock<tools::OwnedSubagentResult<()>>,
    _storage: OnceLock<protocol::ContentReservation>,
}
fn stop_outcome_bytes() -> usize {
    std::mem::size_of::<StopOutcome>() + 2 * std::mem::size_of::<usize>()
}
struct StopMetadata {
    context: tools::DiagnosticContext,
    _storage: OnceLock<protocol::ContentReservation>,
}
#[derive(Clone, Default)]
pub(crate) struct StopReceipt {
    attempt: Option<Arc<StopOutcome>>,
    result: Option<Result<(), Arc<StopDiagnostic>>>,
    first_error: Option<Arc<StopDiagnostic>>,
    diagnostics: Option<Arc<StopDiagnostic>>,
    _metadata: Option<Arc<StopMetadata>>,
}
impl StopReceipt {
    fn result(&self) -> Option<tools::OwnedSubagentResult<()>> {
        self.result.as_ref().map(|result| {
            result
                .as_ref()
                .map(|_| ())
                .map_err(|error| error.error.clone())
        })
    }
    fn failures(&self) -> impl Iterator<Item = Arc<StopDiagnostic>> {
        std::iter::successors(self.diagnostics.clone(), |error| {
            error
                .previous
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
    }
    fn retained(&self) -> impl Iterator<Item = Arc<StopDiagnostic>> {
        self.first_error
            .clone()
            .into_iter()
            .chain(
                self.result
                    .as_ref()
                    .and_then(|result| result.as_ref().err())
                    .cloned(),
            )
            .chain(self.failures())
    }
    fn pending(&self) -> bool {
        self.failures()
            .any(|error| !error.acknowledged.load(Ordering::SeqCst))
    }
}

/// Prepaid before factory bootstrap. One retained failure can coexist with the
/// next actual close and its unwind source; two diagnostic and operation
/// receipts cover that same peak. Further operations must admit their exact
/// nodes before attempting IO.
pub(crate) struct StopFunding {
    context: tools::DiagnosticContext,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    channel: Mutex<Option<(watch::Sender<StopReceipt>, watch::Receiver<StopReceipt>)>>,
    _storage: Option<protocol::ContentReservation>,
}
impl StopFunding {
    fn metadata_bytes() -> usize {
        // Original channel-slot Mutex and ContentWorkspace's available Mutex.
        // Rust 1.88's Darwin implementation lazily allocates each pal mutex.
        std::mem::size_of::<Self>() + 2 * tools::diagnostic_mutex_heap_metadata_bytes()
    }
    pub(crate) fn prepare(
        id: &str,
        budget: Option<&Arc<protocol::ContentBudget>>,
    ) -> Result<Self, protocol::BudgetExceeded> {
        let context = tools::DiagnosticContext::prepare(id, budget)?;
        let node_bytes = stop_node_bytes();
        let watch_bytes = tools::diagnostic_raw_watch_metadata_bytes::<StopReceipt>()
            + std::mem::size_of::<StopMetadata>()
            + 2 * std::mem::size_of::<usize>();
        let bytes = 3 * tools::PreparedDiagnostic::allocation_bytes()
            + 2 * node_bytes
            + tools::diagnostic_oneshot_metadata_bytes::<
                Result<tools::PreparedDiagnostic, tools::Diagnostic>,
            >()
            + watch_bytes
            + 2 * stop_outcome_bytes()
            + Self::metadata_bytes();
        let workspace = budget
            .map(|budget| protocol::ContentWorkspace::reserve_with_items(budget, 5, bytes))
            .transpose()?;
        let storage = workspace
            .as_ref()
            .map(|space| space.take(0, Self::metadata_bytes()))
            .transpose()?;
        let metadata = workspace
            .as_ref()
            .map(|space| space.take(0, watch_bytes))
            .transpose()?;
        let (sender, receiver) = watch::channel(StopReceipt {
            _metadata: Some(Arc::new(StopMetadata {
                context: context.clone(),
                _storage: metadata
                    .map(protocol::ContentReservation::into_storage)
                    .map_or_else(OnceLock::new, OnceLock::from),
            })),
            ..StopReceipt::default()
        });
        Ok(Self {
            context,
            workspace,
            channel: Mutex::new(Some((sender, receiver))),
            _storage: storage,
        })
    }
    pub(crate) fn ensure_budget(
        &mut self,
        budget: &Arc<protocol::ContentBudget>,
        recorded: Option<&watch::Sender<StopReceipt>>,
    ) -> Result<(), protocol::BudgetExceeded> {
        self.context.validate_budget(budget)?;
        if self
            .workspace
            .as_ref()
            .is_some_and(|space| !space.belongs_to(budget))
        {
            return Err(stop_budget_mismatch(budget, 0, 0));
        }
        let sender = recorded
            .cloned()
            .or_else(|| {
                self.channel
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map(|(sender, _)| sender.clone())
            })
            .expect("the original stop channel stays with its handle or runtime");
        let receipt = sender.borrow();
        if let Some(metadata) = &receipt._metadata {
            check_stop_storage(&metadata._storage, budget)?;
            metadata.context.validate_budget(budget)?;
        }
        if let Some(attempt) = &receipt.attempt {
            check_stop_storage(&attempt._storage, budget)?;
            if let Some(Err(error)) = attempt.result.get() {
                error.validate_budget(budget)?;
            }
        }
        for failure in receipt.retained() {
            check_stop_storage(&failure._storage, budget)?;
            failure.error.validate_budget(budget)?;
        }
        if self.workspace.is_none() {
            let node = stop_node_bytes();
            let watch = tools::diagnostic_raw_watch_metadata_bytes::<StopReceipt>()
                + std::mem::size_of::<StopMetadata>()
                + 2 * std::mem::size_of::<usize>();
            let context_unpaid = !self.context.belongs_to(budget);
            let bytes = 3 * tools::PreparedDiagnostic::allocation_bytes()
                + 2 * node
                + tools::diagnostic_oneshot_metadata_bytes::<
                    Result<tools::PreparedDiagnostic, tools::Diagnostic>,
                >()
                + watch
                + 2 * stop_outcome_bytes()
                + Self::metadata_bytes()
                + if context_unpaid {
                    self.context.allocation_bytes()
                } else {
                    0
                };
            self.workspace = Some(protocol::ContentWorkspace::reserve_with_items(
                budget,
                5 + usize::from(context_unpaid),
                bytes,
            )?);
        }
        let space = self.workspace.as_ref().expect("admitted original scope");
        self.context.admit_native_in(space, budget)?;
        if self._storage.is_none() {
            self._storage = Some(space.take(0, Self::metadata_bytes())?);
        }
        if let Some(metadata) = &receipt._metadata {
            let bytes = tools::diagnostic_raw_watch_metadata_bytes::<StopReceipt>()
                + std::mem::size_of::<StopMetadata>()
                + 2 * std::mem::size_of::<usize>();
            attach_stop_storage(&metadata._storage, space, budget, 0, bytes)?;
        }
        if let Some(attempt) = &receipt.attempt {
            attach_stop_storage(&attempt._storage, space, budget, 0, stop_outcome_bytes())?;
            if let Some(Err(error)) = attempt.result.get() {
                error.admit_native_in(space, budget)?;
            }
        }
        for failure in receipt.retained() {
            failure.error.admit_native_in(space, budget)?;
            attach_stop_storage(&failure._storage, space, budget, 1, stop_node_bytes())?;
        }
        // All existing diagnostics are still the original objects. Admit the
        // next exact history operation before taking the handle or doing IO.
        let bytes = 2 * tools::PreparedDiagnostic::allocation_bytes()
            + stop_node_bytes()
            + tools::diagnostic_oneshot_metadata_bytes::<
                Result<tools::PreparedDiagnostic, tools::Diagnostic>,
            >();
        let extra = space.prepare_capacity(3, bytes)?;
        space.supply(extra);
        Ok(())
    }
    fn prepare_outcome(&self) -> Result<Arc<StopOutcome>, protocol::BudgetExceeded> {
        let storage = self
            .workspace
            .as_ref()
            .map(|space| {
                let extra = space.prepare_capacity(0, stop_outcome_bytes())?;
                space.supply(extra);
                space.take(0, stop_outcome_bytes())
            })
            .transpose()?;
        Ok(Arc::new(StopOutcome {
            result: OnceLock::new(),
            _storage: storage
                .map(protocol::ContentReservation::into_storage)
                .map_or_else(OnceLock::new, OnceLock::from),
        }))
    }
    fn reserve_node(
        &self,
    ) -> Result<Option<protocol::ContentReservation>, protocol::BudgetExceeded> {
        let bytes = stop_node_bytes();
        self.workspace
            .as_ref()
            .map(|space| {
                let extra = space.prepare_capacity(1, bytes)?;
                space.supply(extra);
                space.take(1, bytes)
            })
            .transpose()
    }
    pub(crate) fn source(&self) -> Result<tools::PreparedDiagnostic, protocol::BudgetExceeded> {
        let prepared = match &self.workspace {
            Some(space) => {
                let extra =
                    space.prepare_capacity(1, tools::PreparedDiagnostic::allocation_bytes())?;
                space.supply(extra);
                tools::PreparedDiagnostic::prepare_in(space)?
            }
            None => tools::PreparedDiagnostic::prepare(None)?,
        };
        Ok(prepared
            .with_context(self.context.clone())
            .unwrap_or_else(|_| unreachable!("factory diagnostic context uses the same ledger")))
    }
    fn channel(&self) -> (watch::Sender<StopReceipt>, watch::Receiver<StopReceipt>) {
        self.channel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("one original stop channel per child")
    }
    pub(crate) fn workspace(&self) -> Option<&Arc<protocol::ContentWorkspace>> {
        self.workspace.as_ref()
    }
}
fn stop_node_bytes() -> usize {
    std::mem::size_of::<StopDiagnostic>()
        + 2 * std::mem::size_of::<usize>()
        + tools::diagnostic_mutex_heap_metadata_bytes()
}
fn prune_acknowledged_stop_sources(sender: &watch::Sender<StopReceipt>) {
    sender.send_modify(|receipt| {
        // Links only move toward older entries. Every removed node was actually
        // acknowledged by a consumed report; original first_error is untouched.
        let mut current = receipt.diagnostics.clone();
        while let Some(node) = current {
            let mut link = node.previous.lock().unwrap_or_else(|e| e.into_inner());
            while link
                .as_ref()
                .is_some_and(|previous| previous.acknowledged.load(Ordering::SeqCst))
            {
                let older = link
                    .as_ref()
                    .unwrap()
                    .previous
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                *link = older;
            }
            current = link.clone();
        }
        while receipt
            .diagnostics
            .as_ref()
            .is_some_and(|node| node.acknowledged.load(Ordering::SeqCst))
        {
            let older = receipt
                .diagnostics
                .as_ref()
                .unwrap()
                .previous
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            receipt.diagnostics = older;
        }
    });
}
fn stop_budget_mismatch(
    budget: &Arc<protocol::ContentBudget>,
    items: usize,
    bytes: usize,
) -> protocol::BudgetExceeded {
    let state = budget.snapshot();
    protocol::BudgetExceeded {
        requested_items: items,
        requested_bytes: bytes,
        items: state.items,
        bytes: state.bytes,
        max_items: state.max_items,
        max_bytes: state.max_bytes,
    }
}
fn check_stop_storage(
    slot: &OnceLock<protocol::ContentReservation>,
    budget: &Arc<protocol::ContentBudget>,
) -> Result<(), protocol::BudgetExceeded> {
    if slot
        .get()
        .is_some_and(|guard| !Arc::ptr_eq(guard.budget(), budget))
    {
        return Err(stop_budget_mismatch(budget, 0, 0));
    }
    Ok(())
}
fn attach_stop_storage(
    slot: &OnceLock<protocol::ContentReservation>,
    space: &Arc<protocol::ContentWorkspace>,
    budget: &Arc<protocol::ContentBudget>,
    items: usize,
    bytes: usize,
) -> Result<(), protocol::BudgetExceeded> {
    check_stop_storage(slot, budget)?;
    if !space.belongs_to(budget) {
        return Err(stop_budget_mismatch(budget, items, bytes));
    }
    if slot.get().is_some() {
        return Ok(());
    }
    let extra = space.prepare_capacity(items, bytes)?;
    space.supply(extra);
    if let Err(guard) = slot.set(space.take(items, bytes)?.into_storage()) {
        drop(guard);
        check_stop_storage(slot, budget)?;
    }
    Ok(())
}
fn publish_stop_result(
    sender: &watch::Sender<StopReceipt>,
    result: tools::OwnedSubagentResult<()>,
    storage: Option<protocol::ContentReservation>,
) {
    sender.send_modify(|receipt| {
        if let Some(attempt) = &receipt.attempt {
            assert!(
                attempt.result.set(result.clone()).is_ok(),
                "one terminal outcome per actual stop worker"
            );
        }
        match result {
            Ok(()) => receipt.result = Some(Ok(())),
            Err(error) => {
                let existing = receipt
                    .retained()
                    .find(|failure| failure.error.same_source(&error));
                let error = existing.unwrap_or_else(|| {
                    let error = Arc::new(StopDiagnostic {
                        error,
                        acknowledged: AtomicBool::new(false),
                        previous: Mutex::new(receipt.diagnostics.clone()),
                        _storage: storage
                            .map(protocol::ContentReservation::into_storage)
                            .map_or_else(OnceLock::new, OnceLock::from),
                    });
                    receipt.diagnostics = Some(error.clone());
                    error
                });
                if receipt.first_error.is_none() {
                    receipt.first_error = Some(error.clone());
                }
                receipt.result = Some(Err(error));
            }
        }
    });
}
#[cfg(test)]
fn native_stop_message(error: tools::OwnedSubagentError) -> String {
    match error.into_native() {
        SubagentError::Runtime(message)
        | SubagentError::Persistence(message)
        | SubagentError::InvalidArguments(message) => message,
        error => error.to_string(),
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
    stop_rx: Option<watch::Receiver<StopReceipt>>,
    /// The same receipt survives explicit retries, including original cleanup waiters.
    stop_tx: Option<watch::Sender<StopReceipt>>,
    stop_failed: Option<tools::OwnedSubagentError>,
    /// Initial uncommitted records retire after their diagnostic is consumed.
    discard_record: bool,
}
impl Resident {
    fn physically_stopped(&self) -> bool {
        self.stop_rx
            .as_ref()
            .is_some_and(|receipt| matches!(receipt.borrow().result, Some(Ok(()))))
    }
    fn pending_diagnostics(&self) -> bool {
        self.stop_rx
            .as_ref()
            .is_some_and(|receipt| receipt.borrow().pending())
    }
}

struct ManagedRecord {
    record: SubagentRecord,
    message_owner: crate::EventRetainedOwner,
    submission_owner: crate::EventRetainedOwner,
}
impl From<SubagentRecord> for ManagedRecord {
    fn from(record: SubagentRecord) -> Self {
        Self {
            record,
            message_owner: Default::default(),
            submission_owner: Default::default(),
        }
    }
}
impl std::ops::Deref for ManagedRecord {
    type Target = SubagentRecord;
    fn deref(&self) -> &Self::Target {
        &self.record
    }
}
impl serde::Serialize for ManagedRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.record.serialize(serializer)
    }
}
impl ManagedRecord {
    fn set_notice_fields(
        &mut self,
        prompt: PaidNoticeText,
        summary: PaidNoticeText,
        truncated: bool,
    ) {
        let PaidNoticeText {
            text: prompt,
            owner: prompt_owner,
        } = prompt;
        let PaidNoticeText {
            text: summary,
            owner: message_owner,
        } = summary;
        self.record.snapshot.submission_id = Some(prompt);
        self.submission_owner = prompt_owner;
        self.record.snapshot.message = Some(summary);
        self.message_owner = message_owner;
        self.record.snapshot.result_truncated = truncated;
    }
    // Legacy start/reload metadata producers have their own Task4 admission
    // boundary. Never leave a previous notice's claim next to their new data.
    fn replace_legacy_submission(&mut self, submission: String) {
        self.record.snapshot.submission_id = Some(submission);
        self.submission_owner = Default::default();
    }
    fn clear_notice_summary(&mut self) {
        self.record.snapshot.message = None;
        self.message_owner = Default::default();
    }
    fn replace_legacy_summary(&mut self, message: String, truncated: bool) {
        self.record.snapshot.message = Some(message);
        self.message_owner = Default::default();
        self.record.snapshot.result_truncated = truncated;
    }
}

struct ManagerState {
    generation: u64,
    reserved: usize,
    /// Still physically reserved, but the original guard can no longer submit.
    cancelled_before_submit: usize,
    resident: usize,
    disk_total: usize,
    taint: TaintLedger,
    records: BTreeMap<String, ManagedRecord>,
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

struct StopTicket {
    receipt: watch::Receiver<StopReceipt>,
    outcome: Arc<StopOutcome>,
}
impl StopTicket {
    fn new(receipt: watch::Receiver<StopReceipt>) -> Self {
        let outcome = receipt
            .borrow()
            .attempt
            .clone()
            .expect("each actual stop admits its outcome before publication");
        Self { receipt, outcome }
    }
    fn result(&self) -> Option<tools::OwnedSubagentResult<()>> {
        self.outcome.result.get().cloned()
    }
}
impl std::ops::Deref for StopTicket {
    type Target = watch::Receiver<StopReceipt>;
    fn deref(&self) -> &Self::Target {
        &self.receipt
    }
}
impl std::ops::DerefMut for StopTicket {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.receipt
    }
}
enum StopWait {
    Ready(tools::OwnedSubagentResult<()>),
    Watch(StopTicket),
}

struct Shared {
    state: Arc<Mutex<ManagerState>>,
    parent: SubagentParent,
    factory: ChildSessionFactory,
    store: SubagentStore,
    gate: Mutex<Option<SpawnTestGate>>,
    live: Arc<AtomicUsize>,
    live_zero: Arc<Notify>,
    stop_workers: AtomicUsize,
    lifetime: CancellationToken,
    taint_lock: tokio::sync::Mutex<()>,
    stop_lock: tokio::sync::Mutex<()>,
    /// Await per-agent mutexes before `taint_lock`, `stop_lock`, or `state`.
    /// Eviction only uses nonblocking try_lock while holding stop_lock/state;
    /// it releases those outer locks before async stop and retains its guard.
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
    cancelled_before_submit: AtomicBool,
}

impl SlotGuard {
    // All flag/count changes use the same ManagerState lock as physical slots.
    fn cancel_before_submit(&self, state: &mut ManagerState) {
        if self.armed.load(Ordering::SeqCst)
            && !self.cancelled_before_submit.swap(true, Ordering::SeqCst)
        {
            state.cancelled_before_submit += 1;
        }
    }

    fn disarm(&self, state: &mut ManagerState) {
        self.armed.store(false, Ordering::SeqCst);
        if self.cancelled_before_submit.swap(false, Ordering::SeqCst) {
            state.cancelled_before_submit -= 1;
        }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.armed.swap(false, Ordering::SeqCst) {
            state.reserved = state.reserved.saturating_sub(1);
        }
        if self.cancelled_before_submit.swap(false, Ordering::SeqCst) {
            state.cancelled_before_submit -= 1;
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

#[derive(Clone, Copy)]
struct ResidentFollowup<'a> {
    id: &'a str,
    message: &'a str,
    delivery: SubagentDelivery,
    captured_submission: Option<&'a str>,
    captured_live: Option<&'a str>,
    view: &'a ChildView,
}

impl SubagentManager {
    pub fn new(parent: SubagentParent, factory: ChildSessionFactory, boot: SubagentBoot) -> Self {
        let factory = factory.with_changes_if_absent(parent.changes());
        let disk_total = boot.records.len();
        let mut records = BTreeMap::new();
        for record in retain_hot_cache(boot.records) {
            records.insert(record.snapshot.agent_id.clone(), record.into());
        }
        let lifetime = CancellationToken::new();
        let shared = Arc::new(Shared {
            state: Arc::new(Mutex::new(ManagerState {
                generation: 1,
                reserved: 0,
                cancelled_before_submit: 0,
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
            stop_workers: AtomicUsize::new(0),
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
        if shared.parent.events.has_processing() {
            let weak = Arc::downgrade(&shared);
            let budget = shared
                .parent
                .events
                .budget()
                .expect("prepared delivery budget");
            let identity_ready = shared
                .parent
                .events
                .set_presentation_root(&shared.parent.parent_path, &shared.parent.session_id)
                .is_ok();
            shared
                .parent
                .events
                .set_presentation_provider(move |event, inherited| {
                    if !identity_ready {
                        return Err(());
                    }
                    let shared = weak.upgrade().ok_or(())?;
                    prepare_presentation(&shared, event, &budget, inherited)
                });
        }
        install_parent_hooks(&shared);
        let manager = Self {
            shared,
            _lifetime: Arc::new(ManagerLifetime { token: lifetime }),
        };
        test_observer::observe(&manager);
        manager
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

    fn history_only(&self, id: &str) -> Result<bool, SubagentError> {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = state.records.get(id) {
            return Ok(record.history_only);
        }
        drop(state);
        Ok(self.shared.store.read_record(id)?.history_only)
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
            if self.history_only(id)? {
                return Ok(Vec::new());
            }
            return Err(transcript_unavailable());
        };
        read_transcript_file(self.shared.store.directory(), Path::new(&path))
    }

    fn read_association_transcript(
        &self,
        a: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
        selected_id: Option<&str>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        let path = a.history_path.as_ref().ok_or(SubagentError::NotFound)?;
        let checked = checked_transcript_path(self.shared.store.directory(), path)?;
        if selected_id.is_some() {
            let directory =
                child_history_dir(&a.parent_history_path).map_err(SubagentError::Persistence)?;
            if checked.parent() != Some(directory.as_path()) {
                return Err(SubagentError::NotFound);
            }
        }
        let (records, _holds) =
            read_fork_records(&a.parent_history_path, &Some(budget.clone()), selected_id)
                .map_err(SubagentError::Persistence)?;
        let record = records.get(&a.agent_id).ok_or(SubagentError::NotFound)?;
        if checked_child_path(&a.parent_history_path, record).map_err(SubagentError::Persistence)?
            != checked
        {
            return Err(SubagentError::NotFound);
        }
        let (bytes, guard) =
            chat::SessionTransactions::read_owned_file_reserved(&checked, Some(budget))
                .map_err(|e| SubagentError::Persistence(e.to_string()))?;
        let items = read_transcript(std::io::BufReader::new(std::io::Cursor::new(bytes)))?;
        Ok((items, guard.ok_or_else(transcript_unavailable)?))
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
        let Some(record) = state.records.get(id).map(|entry| entry.record.clone()) else {
            drop(state);
            return self.lookup_disk(id);
        };
        let mut snap = record.snapshot.clone();
        if let Some(resident) = state
            .runtimes
            .get(id)
            .filter(|runtime| !runtime.physically_stopped())
        {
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
                by_id.insert(record.snapshot.agent_id.clone(), record.record.clone());
            }
            for record in by_id.values_mut() {
                if let Some(resident) = state
                    .runtimes
                    .get(&record.snapshot.agent_id)
                    .filter(|runtime| !runtime.physically_stopped())
                {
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
        self.spawn_owned(message, cancel)
            .await
            .map_err(tools::OwnedSubagentError::into_native)
    }

    pub async fn spawn_owned(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> tools::OwnedSubagentResult<SubagentSpawnResult> {
        if !self.shared.parent.subagents_enabled {
            return Err(tools::OwnedSubagentError::StaticRuntime(
                "subagents cannot spawn",
            ));
        }
        ensure_admitting(&self.shared).map_err(tools::OwnedSubagentError::from_native)?;
        let call = CancellationToken::new();
        let abort = CallAbort(call.clone());
        let (tx, rx) = tools::diagnostic_channel(self.shared.parent.events.budget().as_ref(), None)
            .map_err(tools::OwnedSubagentError::Quota)?;
        let live = LiveGuard::acquire(&self.shared);
        if self.shared.lifetime.is_cancelled() || !admission_is_open(&self.shared) {
            return Err(SubagentError::ShuttingDown.into());
        }
        let shared = Arc::clone(&self.shared);
        let caller = cancel.clone();
        let call_for_task = call.clone();
        tokio::spawn(async move {
            let _live = live;
            run_spawn(shared, caller, call_for_task, message, tx).await;
        });
        let result = match rx.await {
            Ok(result) => result,
            Err(_) => Err(SubagentError::Cancelled.into()),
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
        self.send_message_owned(id, message, delivery, cancel)
            .await
            .map_err(tools::OwnedSubagentError::into_native)
    }

    pub async fn send_message_owned(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> tools::OwnedSubagentResult<String> {
        if self.shared.lifetime.is_cancelled() {
            return Err(SubagentError::ShuttingDown.into());
        }
        if message.trim().is_empty() {
            return Err(tools::OwnedSubagentError::StaticInvalidArguments(
                "Message must not be blank.",
            ));
        }
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(tools::OwnedSubagentError::StaticInvalidArguments(
                "Message exceeds 64 KiB.",
            ));
        }
        if cancel.is_cancelled() {
            return Err(SubagentError::Cancelled.into());
        }
        if !valid_agent_id(id) {
            return Err(SubagentError::NotFound.into());
        }
        let agent_lock = agent_mutex(&self.shared, id);
        let _guard = agent_lock.lock_owned().await;
        if self.shared.lifetime.is_cancelled() {
            return Err(SubagentError::ShuttingDown.into());
        }
        if cancel.is_cancelled() {
            return Err(SubagentError::Cancelled.into());
        }
        ensure_admitting(&self.shared).map_err(tools::OwnedSubagentError::from_native)?;
        match self
            .route_send(id)
            .map_err(tools::OwnedSubagentError::from_native)?
        {
            SendRoute::Resident => self
                .submit_resident(id, message, delivery, cancel)
                .await
                .map_err(tools::OwnedSubagentError::from_native),
            SendRoute::Reload => {
                self.detach_reload_owned(id, message, delivery, cancel, _guard)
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
            if record.history_only {
                return Err(SubagentError::NotResumable);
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
            return Err(SubagentError::NotResumable);
        }
        drop(state);
        let record = self.shared.store.read_record(id)?;
        if record.parent_session_id != parent {
            return Err(SubagentError::NotFound);
        }
        if record.history_only || !record.reloadable {
            return Err(SubagentError::NotResumable);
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
            let resident = state.runtimes.get(id).ok_or(SubagentError::NotResumable)?;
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
            self.keep_landed_followup(&followup, &mut accept_rx, kept_id, charged)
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
                self.keep_landed_followup(&followup, &mut accept_rx, kept_id, charged)
                    .await?;
                drop(done_rx);
                return Err(err);
            }
        };
        drop(done_rx);
        self.record_resident_segment(&followup, &submission)?;
        Ok(submission)
    }

    /// Cancel can win after the child has already accepted. The child still runs
    /// that text, so the shown segment has to move with it.
    async fn keep_landed_followup(
        &self,
        followup: &ResidentFollowup<'_>,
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
        followup: &ResidentFollowup<'_>,
        returned_id: &str,
    ) -> Result<(), SubagentError> {
        let ResidentFollowup {
            id,
            message,
            delivery,
            captured_submission,
            captured_live,
            view,
        } = *followup;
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
            let record = &mut record.record;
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

    async fn detach_reload_owned(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
        guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> tools::OwnedSubagentResult<String> {
        let call = CancellationToken::new();
        let abort = CallAbort(call.clone());
        let (tx, rx) = tools::diagnostic_channel(self.shared.parent.events.budget().as_ref(), None)
            .map_err(tools::OwnedSubagentError::Quota)?;
        let live = LiveGuard::acquire(&self.shared);
        if self.shared.lifetime.is_cancelled() || !admission_is_open(&self.shared) {
            return Err(SubagentError::ShuttingDown.into());
        }
        let shared = Arc::clone(&self.shared);
        let caller = cancel.clone();
        let call_for_task = call.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let _guard = guard;
            let _live = live;
            run_reload(shared, caller, call_for_task, id, message, delivery, tx).await;
        });
        let result = match rx.await {
            Ok(result) => result,
            Err(_) => Err(SubagentError::Cancelled.into()),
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
        // Historical-only children have no producer that could wake a waiter.
        // Report their terminal state immediately when no live work can progress.
        {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.reserved == 0
                && state.loading.is_empty()
                && state.stopping.is_empty()
                && state.runtimes.values().all(Resident::physically_stopped)
            {
                let updated = state
                    .records
                    .values()
                    .filter(|r| r.history_only)
                    .map(|r| SubagentUpdate {
                        agent_id: r.snapshot.agent_id.clone(),
                        status: r.snapshot.status,
                    })
                    .collect::<Vec<_>>();
                if !updated.is_empty() {
                    return Ok(SubagentWaitResult {
                        truncated: state.disk_total > updated.len(),
                        updated,
                        timed_out: false,
                        interrupted: false,
                    });
                }
            }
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
        if !valid_agent_id(id) {
            return Err(SubagentError::NotFound);
        }
        if self.history_only(id)? {
            return Err(SubagentError::NotResumable);
        }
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
            if previous == SubagentStatus::Running {
                if let Some(handle) = &resident.handle {
                    handle.cancel_immediate_turn();
                }
            }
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
        dispatch_stop(Arc::clone(&self.shared), StopKind::Close)
            .await
            .map_err(tools::OwnedSubagentError::into_native)
    }

    pub async fn shutdown(&self) -> Result<(), SubagentError> {
        dispatch_stop(Arc::clone(&self.shared), StopKind::Shutdown)
            .await
            .map_err(tools::OwnedSubagentError::into_native)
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

fn targeted_association(
    shared: &Shared,
    parent: &Path,
    id: &str,
    minimal: bool,
    budget: Arc<protocol::ContentBudget>,
) -> Result<tools::SubagentAssociations, SubagentError> {
    if !valid_agent_id(id) {
        return Err(SubagentError::NotFound);
    }
    let root = &shared.parent.parent_path;
    if parent != root
        && !parent.starts_with(child_history_dir(root).map_err(SubagentError::Persistence)?)
    {
        return Err(SubagentError::NotFound);
    }
    let mut reservations = Vec::new();
    let record = if parent == root {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = state.records.get(id) {
            let live = state
                .runtimes
                .get(id)
                .filter(|runtime| !runtime.physically_stopped());
            let live_id = live.map(|r| {
                r.view
                    .live_submission
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            });
            let bytes = record.snapshot.projection_bytes(minimal)
                + record.parent_session_id.len()
                + live_id
                    .as_ref()
                    .and_then(|s| s.as_ref())
                    .map_or(0, String::len);
            reservations.push(
                budget
                    .try_reserve(0, bytes)
                    .map_err(|e| SubagentError::Runtime(e.to_string()))?,
            );
            let mut snapshot = record.snapshot.clone_for_projection(minimal);
            if let Some(id) = live_id.as_ref().and_then(|s| s.as_ref()) {
                snapshot.submission_id = Some(id.clone());
            }
            if let Some(live) = live {
                if let Some(status) = *live
                    .view
                    .live_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                {
                    snapshot.status = status;
                }
            }
            Some(super::live_metadata::LiveRecord {
                version: record.version,
                parent_session_id: record.parent_session_id.clone(),
                history_only: record.history_only,
                snapshot,
            })
        } else {
            None
        }
    } else {
        None
    };
    let record = match record {
        Some(record) => record,
        None => {
            let dir = child_history_dir(parent).map_err(SubagentError::Persistence)?;
            for path in [dir.parent().ok_or(SubagentError::NotFound)?, dir.as_path()] {
                let metadata =
                    std::fs::symlink_metadata(path).map_err(|_| SubagentError::NotFound)?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(SubagentError::NotFound);
                }
            }
            let (record, hold) =
                super::live_metadata::read(&dir.join(format!("{id}.meta.json")), minimal, &budget)
                    .map_err(SubagentError::Persistence)?;
            reservations.push(hold);
            record
        }
    };
    if record.version != 1
        || record.snapshot.agent_id != id
        || parent.file_stem().and_then(|s| s.to_str()) != Some(record.parent_session_id.as_str())
    {
        return Err(SubagentError::NotFound);
    }
    let bytes = std::mem::size_of::<tools::SubagentAssociation>()
        + id.len()
        + parent.as_os_str().len()
        + record
            .snapshot
            .session_path
            .as_ref()
            .map_or(0, |p| p.len().saturating_mul(2));
    reservations.push(
        budget
            .try_reserve(0, bytes)
            .map_err(|e| SubagentError::Runtime(e.to_string()))?,
    );
    let history_path = record
        .snapshot
        .session_path
        .as_deref()
        .map(|path| checked_child_snapshot_path(parent, path))
        .transpose()
        .map_err(SubagentError::Persistence)?;
    let native_id = history_path
        .as_ref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::to_owned);
    let (cancellable, active_turn_id) = if parent == root {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let live = state
            .runtimes
            .get(id)
            .filter(|runtime| !runtime.physically_stopped());
        let active = if let Some(live) = live {
            live.view.admission.inspect_running_prompt_id(|active| {
                reservations.push(
                    budget
                        .try_reserve(0, active.map_or(0, str::len))
                        .map_err(|e| SubagentError::Runtime(e.to_string()))?,
                );
                Ok::<_, SubagentError>(active.map(str::to_owned))
            })?
        } else {
            None
        };
        let cancellable = !record.history_only
            && live.is_some_and(|r| {
                r.handle.is_some() && r.stop_rx.is_none() && r.stop_failed.is_none()
            })
            && active.is_some();
        (cancellable, active)
    } else {
        (false, None)
    };
    Ok(tools::SubagentAssociations {
        entries: vec![tools::SubagentAssociation {
            parent_history_path: parent.to_path_buf(),
            parent_native_id: record.parent_session_id,
            agent_id: id.to_owned(),
            native_id,
            history_path,
            history_only: record.history_only,
            cancellable,
            active_turn_id,
            snapshot: record.snapshot,
        }],
        reservations,
    })
}

#[derive(Clone)]
pub(crate) struct PreparedPresentationCache {
    shared: std::sync::Weak<Shared>,
    cache: std::sync::Weak<crate::session::PresentationCache>,
    entry: Arc<crate::PresentationAssociation>,
    expected: Option<Arc<crate::PresentationAssociation>>,
}
impl PreparedPresentationCache {
    pub(crate) fn commit(&self) {
        let (Some(shared), Some(cache)) = (self.shared.upgrade(), self.cache.upgrade()) else {
            return;
        };
        // Publication runs outside delivery locks. State -> cache is the sole
        // combined order, and neither path awaits or performs disk I/O here.
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state
            .records
            .get(&self.entry.association.agent_id)
            .is_some_and(|record| record.snapshot == self.entry.association.snapshot)
        {
            return;
        }
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        let unchanged = match (&*cache, &self.expected) {
            (Some(current), Some(expected)) => Arc::ptr_eq(current, expected),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            *cache = Some(self.entry.clone());
        }
    }
}

fn prepare_presentation(
    shared: &Arc<Shared>,
    event: &SessionEvent,
    budget: &Arc<protocol::ContentBudget>,
    inherited: Option<&crate::EventPresentation>,
) -> Result<Option<Arc<crate::EventPresentation>>, ()> {
    if !matches!(
        event,
        SessionEvent::SubagentUpdated { .. }
            | SessionEvent::SubagentStatusChanged { .. }
            | SessionEvent::SubagentTranscript { .. }
    ) {
        return Ok(None);
    }
    let mut count = 1usize;
    let mut inner = event;
    while let SessionEvent::SubagentTranscript { event, .. } = inner {
        count = count.checked_add(1).ok_or(())?;
        inner = event;
    }
    if count > 128 {
        return Err(());
    }
    let metadata = budget
        .try_reserve(
            0,
            std::mem::size_of::<crate::EventPresentation>()
                + count
                    * (std::mem::size_of::<Arc<crate::PresentationAssociation>>()
                        + std::mem::size_of::<Arc<()>>()
                        + std::mem::size_of::<bool>()
                        + std::mem::size_of::<PreparedPresentationCache>())
                + 2 * std::mem::size_of::<usize>(),
        )
        .map_err(|_| ())?;
    let mut associations = Vec::with_capacity(count);
    let mut metadata_changed = Vec::with_capacity(count);
    let mut pending_caches = Vec::with_capacity(count);
    if let Some(inherited) = inherited {
        pending_caches.extend(inherited.pending_caches.iter().cloned());
    }
    collect_presentation(
        shared,
        &shared.parent.parent_path,
        event,
        budget,
        inherited,
        &mut PresentationCollection {
            output: &mut associations,
            changed: &mut metadata_changed,
            pending: &mut pending_caches,
        },
    )?;
    Ok(Some(Arc::new(crate::EventPresentation {
        associations,
        sources: Vec::new(),
        root_source: None,
        metadata_changed,
        pending_caches,
        _metadata: metadata,
    })))
}

struct PresentationCollection<'a> {
    output: &'a mut Vec<Arc<crate::PresentationAssociation>>,
    changed: &'a mut Vec<bool>,
    pending: &'a mut Vec<PreparedPresentationCache>,
}

fn collect_presentation(
    shared: &Arc<Shared>,
    parent: &Path,
    event: &SessionEvent,
    budget: &Arc<protocol::ContentBudget>,
    inherited: Option<&crate::EventPresentation>,
    collection: &mut PresentationCollection<'_>,
) -> Result<(), ()> {
    let (id, minimal, refresh, inner) = match event {
        SessionEvent::SubagentUpdated { snapshot } => {
            (snapshot.agent_id.as_str(), false, true, None)
        }
        SessionEvent::SubagentStatusChanged { patch } => {
            (patch.agent_id.as_str(), true, false, None)
        }
        SessionEvent::SubagentTranscript {
            agent_id, event, ..
        } => {
            let mut leaf = event.as_ref();
            while let SessionEvent::SubagentTranscript { event, .. } = leaf {
                leaf = event;
            }
            let terminal = matches!(
                leaf,
                SessionEvent::TurnEnded { .. }
                    | SessionEvent::PromptCompletedBeforeStart { .. }
                    | SessionEvent::SubagentStatusChanged { .. }
            );
            (agent_id.as_str(), terminal, false, Some(event.as_ref()))
        }
        _ => return Ok(()),
    };
    if let Some((index, entry)) = inherited.and_then(|p| {
        p.associations.iter().enumerate().find(|(_, entry)| {
            entry.association.parent_history_path == parent && entry.association.agent_id == id
        })
    }) {
        // The ancestor selected above supplies the parent path; the nested
        // snapshot was paid and validated by that child's own manager.
        if let SessionEvent::SubagentTranscript {
            source: Some(source),
            ..
        } = event
        {
            if entry.association.native_id.as_deref() != Some(source.owner.session_id.as_str()) {
                return Err(());
            }
        }
        collection.output.push(entry.clone());
        collection.changed.push(
            inherited
                .and_then(|p| p.metadata_changed.get(index))
                .copied()
                .unwrap_or(false),
        );
        if let Some(inner) = inner {
            collect_presentation(
                shared,
                entry.association.history_path.as_deref().ok_or(())?,
                inner,
                budget,
                inherited,
                collection,
            )?;
        }
        return Ok(());
    }
    // Provider reads release state before cache. Publication alone uses the
    // state -> cache order; neither path reacquires the transition lock.
    let view = if parent == shared.parent.parent_path {
        shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtimes
            .get(id)
            .filter(|runtime| !runtime.physically_stopped())
            .map(|r| r.view.clone())
    } else {
        None
    };
    let cached = view.as_ref().and_then(|view| {
        view.presentation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    });
    let reusable = !refresh
        && cached
            .as_ref()
            .is_some_and(|entry| minimal || entry.complete);
    let entry = if reusable {
        cached.as_ref().expect("reusable presentation").clone()
    } else {
        let snapshot = match event {
            SessionEvent::SubagentUpdated { snapshot } => Some(snapshot),
            _ => None,
        };
        let entry = prepare_association(
            shared,
            parent,
            id,
            minimal,
            snapshot,
            budget,
            cached.as_ref().map(|entry| entry.projection_id.as_str()),
        )?;
        entry
    };
    collection.changed.push(!reusable && !minimal);
    if !reusable && entry.association.history_path.is_some() {
        if let Some(view) = &view {
            collection.pending.push(PreparedPresentationCache {
                shared: Arc::downgrade(shared),
                cache: Arc::downgrade(&view.presentation),
                entry: entry.clone(),
                expected: cached,
            });
        }
    }
    collection.output.push(entry.clone());
    if let Some(inner) = inner {
        if matches!(
            inner,
            SessionEvent::SubagentUpdated { .. }
                | SessionEvent::SubagentStatusChanged { .. }
                | SessionEvent::SubagentTranscript { .. }
        ) {
            collect_presentation(
                shared,
                entry.association.history_path.as_deref().ok_or(())?,
                inner,
                budget,
                inherited,
                collection,
            )?;
        }
    }
    Ok(())
}

fn prepare_association(
    shared: &Shared,
    parent: &Path,
    id: &str,
    minimal: bool,
    snapshot: Option<&tools::SubagentSnapshot>,
    budget: &Arc<protocol::ContentBudget>,
    frozen_identity: Option<&str>,
) -> Result<Arc<crate::PresentationAssociation>, ()> {
    let metadata = budget
        .try_reserve(
            0,
            std::mem::size_of::<crate::PresentationAssociation>()
                + 2 * std::mem::size_of::<usize>(),
        )
        .map_err(|_| ())?;
    let mut tree =
        targeted_association(shared, parent, id, minimal, budget.clone()).map_err(|_| ())?;
    let mut association = tree.entries.pop().ok_or(())?;
    tree.reservations.push(metadata);
    if let Some(snapshot) = snapshot {
        tree.reservations.push(
            budget
                .try_reserve(0, snapshot.projection_bytes(false))
                .map_err(|_| ())?,
        );
        association.snapshot = snapshot.clone();
    }
    let root_identity = shared.parent.events.presentation_root();
    let journal_path = root_identity
        .as_ref()
        .map_or(shared.parent.parent_path.as_path(), |root| {
            root.path.as_path()
        });
    let root_native = root_identity
        .as_ref()
        .map_or(shared.parent.session_id.as_str(), |root| {
            root.native.as_str()
        });
    let projection_id = if let Some(identity) = frozen_identity {
        tree.reservations
            .push(budget.try_reserve(0, identity.len()).map_err(|_| ())?);
        identity.to_owned()
    } else {
        let (identity, guard) =
            chat::ProjectionJournal::association_identity(journal_path, parent, id, budget)
                .map_err(|_| ())?;
        tree.reservations.push(guard);
        match identity {
            Some(identity) => identity,
            None => {
                let key_guard = budget
                    .try_reserve(
                        0,
                        chat::projection_allocation_bound(
                            &(parent, id),
                            budget.snapshot().max_bytes,
                        ),
                    )
                    .map_err(|_| ())?;
                let bytes = "child-"
                    .len()
                    .saturating_add(root_native.len())
                    .saturating_add(1 + 64);
                tree.reservations
                    .push(budget.try_reserve(0, bytes).map_err(|_| ())?);
                let key = serde_json::to_string(&(parent, id)).map_err(|_| ())?;
                let identity = format!(
                    "child-{}-{}",
                    root_native,
                    chat::ProjectionJournal::public_association_id(&key)
                );
                drop(key_guard);
                identity
            }
        }
    };
    Ok(Arc::new(crate::PresentationAssociation {
        association,
        projection_id,
        complete: !minimal,
        _holds: tree.reservations,
    }))
}

#[async_trait]
impl SubagentControl for SubagentManager {
    fn stop_workers_for_test(&self) -> usize {
        self.shared.stop_workers.load(Ordering::SeqCst)
    }

    async fn association(
        &self,
        parent: &Path,
        id: &str,
        minimal: bool,
        budget: Arc<protocol::ContentBudget>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        targeted_association(&self.shared, parent, id, minimal, budget)
    }
    async fn associations(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        let root = &self.shared.parent.parent_path;
        let mut queue = std::collections::VecDeque::from([root.clone()]);
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        let mut reservations = Vec::new();
        while let Some(parent) = queue.pop_front() {
            if !seen.insert(parent.clone()) {
                return Err(SubagentError::Runtime("cyclic child history".into()));
            }
            let (mut records, holds) =
                read_fork_records(&parent, &budget, None).map_err(SubagentError::Runtime)?;
            reservations.extend(holds);
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if &parent == root {
                records.extend(
                    state
                        .records
                        .iter()
                        .map(|(id, entry)| (id.clone(), entry.record.clone()))
                        .collect::<BTreeMap<_, _>>(),
                );
            }
            for (id, record) in records {
                let mut snapshot = record.snapshot.clone();
                let live = if &parent == root {
                    state
                        .runtimes
                        .get(&id)
                        .filter(|runtime| !runtime.physically_stopped())
                } else {
                    None
                };
                if let Some(live) = live {
                    overlay_live(&mut snapshot, &live.view);
                }
                let history_path = if record.snapshot.session_path.is_some() {
                    Some(checked_child_path(&parent, &record).map_err(SubagentError::Persistence)?)
                } else {
                    None
                };
                let native_id = history_path
                    .as_ref()
                    .and_then(|p| p.file_stem())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
                let cancellable = !record.history_only
                    && live.is_some_and(|r| {
                        r.handle.is_some()
                            && r.stop_rx.is_none()
                            && r.stop_failed.is_none()
                            && r.view
                                .admission
                                .inspect_running_prompt_id(|id| id.is_some())
                    });
                if let Some(path) = &history_path {
                    queue.push_back(path.clone());
                }
                let active_turn_id = live.and_then(|r| r.view.admission.running_prompt_id());
                let entry = tools::SubagentAssociation {
                    active_turn_id,
                    parent_history_path: parent.clone(),
                    parent_native_id: record.parent_session_id,
                    agent_id: id,
                    native_id,
                    history_path,
                    history_only: record.history_only,
                    cancellable,
                    snapshot,
                };
                if let Some(budget) = &budget {
                    reservations.push(
                        budget
                            .try_reserve(
                                1,
                                chat::projection_allocation_bound(
                                    &entry,
                                    budget.snapshot().max_bytes,
                                ),
                            )
                            .map_err(|e| SubagentError::Runtime(e.to_string()))?,
                    );
                }
                entries.push(entry);
            }
        }
        Ok(tools::SubagentAssociations {
            entries,
            reservations,
        })
    }

    fn association_transcript(
        &self,
        a: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.read_association_transcript(a, budget, None)
    }

    fn replay_association_transcript(
        &self,
        a: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.read_association_transcript(a, budget, Some(&a.agent_id))
    }

    async fn freeze_for_fork(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, SubagentError> {
        let owner = close_admission_for_rewind(&self.shared)
            .ok_or_else(|| SubagentError::Runtime("subagent tree is busy".into()))?;
        let hold = ForkAdmission {
            shared: Arc::clone(&self.shared),
            owner,
        };
        let (memory, owners, memory_content) = {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.reserved > 0
                || !state.loading.is_empty()
                || !state.stopping.is_empty()
                || state.taint.pending > 0
            {
                return Err(SubagentError::Runtime("subagent tree is busy".into()));
            }
            let mut owners = BTreeMap::new();
            for (id, runtime) in &state.runtimes {
                if runtime.stop_failed.is_some()
                    || runtime.stop_rx.is_some()
                    || runtime.view.admission.running_prompt_id().is_some()
                    || runtime.view.admission.any_queued()
                    || runtime.view.admission.queued_pending()
                {
                    return Err(SubagentError::Runtime("subagent tree is busy".into()));
                }
                let handle = runtime.handle.as_ref().ok_or_else(|| {
                    SubagentError::Runtime("child shutdown is unconfirmed".into())
                })?;
                owners.insert(
                    id.clone(),
                    handle.fork_handle().map_err(SubagentError::Runtime)?,
                );
            }
            let memory_content = match &budget {
                Some(budget) => Some(
                    budget
                        .try_reserve(
                            0,
                            chat::projection_allocation_bound(
                                &state.records,
                                budget.snapshot().max_bytes,
                            ),
                        )
                        .map_err(|e| SubagentError::Runtime(e.to_string()))?,
                ),
                None => None,
            };
            (
                state
                    .records
                    .iter()
                    .map(|(id, entry)| (id.clone(), entry.record.clone()))
                    .collect::<BTreeMap<_, _>>(),
                owners,
                memory_content,
            )
        };
        let (mut records, metadata_holds) =
            read_fork_records(&self.shared.parent.parent_path, &budget, None)
                .map_err(SubagentError::Runtime)?;
        records.extend(memory);
        let mut tree = protocol::ForkTree::default();
        tree.holds.push(Box::new(hold));
        tree.holds.push(Box::new(metadata_holds));
        tree.holds.push(Box::new(memory_content));
        // The same lock order as send/reload. Never retain a std state lock over await.
        for id in records.keys() {
            let guard = agent_mutex(&self.shared, id)
                .try_lock_owned()
                .map_err(|_| SubagentError::Runtime("child operation is busy".into()))?;
            tree.holds.push(Box::new(guard));
        }
        for (id, record) in records {
            if owners.contains_key(&id)
                && matches!(
                    record.snapshot.status,
                    SubagentStatus::Pending | SubagentStatus::Running
                )
            {
                return Err(SubagentError::Runtime(
                    "child is not at a safe point".into(),
                ));
            }
            if record.snapshot.session_path.is_none() {
                tree.interrupted.push(protocol::ForkInterrupted {
                    agent_id: id,
                    parent_native_id: record.parent_session_id.clone(),
                    metadata: fork_metadata(&self.shared.parent.parent_path, record)
                        .map_err(SubagentError::Runtime)?,
                });
                continue;
            }
            let path = checked_child_path(&self.shared.parent.parent_path, &record)
                .map_err(SubagentError::Runtime)?;
            let (history, descendants) = if let Some(owner) = owners.get(&id) {
                owner
                    .freeze(budget.clone())
                    .await
                    .map_err(SubagentError::Runtime)?
            } else {
                let history = chat::SessionTransactions::freeze_disk_history(&path, budget.clone())
                    .map_err(|e| SubagentError::Runtime(e.to_string()))?;
                let descendants = freeze_disk_tree(&path, budget.clone())
                    .await
                    .map_err(SubagentError::Runtime)?;
                (history, descendants)
            };
            tree.children.push(protocol::ForkChild {
                agent_id: id,
                parent_native_id: record.parent_session_id.clone(),
                history,
                descendants,
                metadata: fork_metadata(&self.shared.parent.parent_path, record)
                    .map_err(SubagentError::Runtime)?,
            });
        }
        Ok(tree)
    }

    async fn spawn(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        SubagentManager::spawn(self, message, cancel).await
    }

    async fn send_message_owned(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> tools::OwnedSubagentResult<String> {
        SubagentManager::send_message_owned(self, id, message, delivery, cancel).await
    }

    async fn spawn_owned(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> tools::OwnedSubagentResult<SubagentSpawnResult> {
        SubagentManager::spawn_owned(self, message, cancel).await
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

    async fn close_all_owned(&self) -> tools::OwnedSubagentResult<()> {
        dispatch_stop(Arc::clone(&self.shared), StopKind::Close).await
    }
    async fn shutdown_owned(&self) -> tools::OwnedSubagentResult<()> {
        dispatch_stop(Arc::clone(&self.shared), StopKind::Shutdown).await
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
            cancelled_before_submit: AtomicBool::new(false),
        },
        generation,
    ))
}

enum AttemptReply {
    Spawn(tools::DiagnosticSender<tools::OwnedSubagentResult<SubagentSpawnResult>>),
    Reload(tools::DiagnosticSender<tools::OwnedSubagentResult<String>>),
}
impl AttemptReply {
    fn error(self, error: tools::OwnedSubagentError) {
        match self {
            Self::Spawn(reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Reload(reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

struct Attempt {
    /// The original reply owner can acknowledge only a known pre-submit cancel
    /// while this same detached Attempt continues owning physical cleanup.
    reply: Option<AttemptReply>,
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
    /// The same reload's cancellation notice, funded before its Cmd can be sent.
    /// The detached Attempt keeps it through actual acceptance and shutdown.
    reload_notice_workspace: Option<Arc<protocol::ContentWorkspace>>,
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
    reply: tools::DiagnosticSender<tools::OwnedSubagentResult<SubagentSpawnResult>>,
) {
    let mut attempt = Attempt {
        reply: Some(AttemptReply::Spawn(reply)),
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
        reload_notice_workspace: None,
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
    if let Some(AttemptReply::Spawn(reply)) = attempt.reply.take() {
        let _ = reply.send(result.map_err(tools::OwnedSubagentError::from_native));
    }
}

async fn run_reload(
    shared: Arc<Shared>,
    caller: CancellationToken,
    call: CancellationToken,
    id: String,
    message: String,
    delivery: SubagentDelivery,
    reply: tools::DiagnosticSender<tools::OwnedSubagentResult<String>>,
) {
    let mut attempt = Attempt {
        reply: Some(AttemptReply::Reload(reply)),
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
        reload_notice_workspace: None,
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
    if let Some(AttemptReply::Reload(reply)) = attempt.reply.take() {
        let _ = reply.send(result.map_err(tools::OwnedSubagentError::from_native));
    }
}

impl Attempt {
    fn report_cleanup_failure(&mut self, error: impl Into<tools::OwnedSubagentError>) {
        if let Some(reply) = self.reply.take() {
            reply.error(error.into());
        }
    }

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
                .ok_or(SubagentError::NotResumable)?;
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
                    note_reload_failure(&self.shared, &id, error);
                    return Err(SubagentError::NotResumable);
                }
            }
        };
        if let Err(error) = self
            .shared
            .parent
            .config_resolver
            .preflight_runtime(&config)
        {
            note_reload_failure(&self.shared, &id, error);
            return Err(SubagentError::NotResumable);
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
                if record.history_only || !record.reloadable {
                    return Err(SubagentError::NotResumable);
                }
                state.loading.insert(id);
                return Ok(());
            }
        }
        let record = self.shared.store.read_record(&id)?;
        if record.parent_session_id != parent {
            return Err(SubagentError::NotFound);
        }
        if record.history_only || !record.reloadable {
            return Err(SubagentError::NotResumable);
        }
        let mut state = self.lock_state();
        if let Some(existing) = state.records.get(&id) {
            if existing.parent_session_id != parent {
                return Err(SubagentError::NotFound);
            }
            if existing.history_only || !existing.reloadable {
                return Err(SubagentError::NotResumable);
            }
        } else {
            state.records.insert(id.clone(), record.into());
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
        let slot = Arc::new(Mutex::new(None));
        self.slot = Some(slot.clone());
        let started = Arc::new(AtomicBool::new(false));
        let (ready, handoff) = oneshot::channel();
        let factory = self
            .shared
            .factory
            .clone()
            .with_diagnostic_budget(self.shared.parent.events.budget());
        let agent_id = self.agent_id.clone();
        let result = self
            .await_factory_handoff(
                factory.reload_tracked_with_handoff(
                    config,
                    path,
                    slot.clone(),
                    agent_id,
                    started.clone(),
                    ready,
                ),
                started,
                handoff,
                call,
                caller,
            )
            .await;
        self.handle = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        result?;
        if self.handle.is_none() {
            return Err(SubagentError::Runtime(
                "child session handle missing".into(),
            ));
        }
        Ok(())
    }

    async fn await_factory_handoff(
        &mut self,
        creation: impl std::future::Future<Output = Result<(), HostError>>,
        bootstrap_started: Arc<AtomicBool>,
        mut handoff: oneshot::Receiver<()>,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        tokio::pin!(creation);
        let result = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            result = &mut creation => result.map_err(host_err),
        };
        if matches!(result, Err(SubagentError::Cancelled)) {
            // The original detached Attempt remains the external owner. Before
            // bootstrap there is nothing to join; after it starts, keep its
            // factory Future and resident lease until the real slot handoff.
            let started = bootstrap_started.load(Ordering::SeqCst)
                && matches!(handoff.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            if started {
                // No prompt Cmd has been submitted at this factory boundary.
                // Acknowledge cancellation without releasing the original
                // Attempt, resident lease, SlotGuard or LiveGuard.
                self.rollback_unaccepted_taint().await;
                self.report_cleanup_failure(SubagentError::Cancelled);
            }
            self.park_spawn_gate(SpawnPause::CancelledFactoryBeforeHandoff)
                .await;
            if started {
                tokio::select! {
                    _ = &mut handoff => {},
                    _ = &mut creation => {},
                }
            }
        }
        result
    }

    fn remember_pending(&mut self, config: &ChildSessionConfig) -> Result<(), SubagentError> {
        let id = uuid::Uuid::now_v7().to_string();
        let now = utc_now();
        let record = SubagentRecord {
            history_only: false,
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
            state.records.insert(id.clone(), record.into());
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
        let factory = self
            .shared
            .factory
            .clone()
            .with_diagnostic_budget(self.shared.parent.events.budget());
        let agent_id = self.agent_id.clone();
        let started = Arc::new(AtomicBool::new(false));
        let (ready, handoff) = oneshot::channel();
        let created = self
            .await_factory_handoff(
                factory.create_tracked_with_handoff(
                    config,
                    slot.clone(),
                    agent_id,
                    Some(started.clone()),
                    Some(ready),
                ),
                started,
                handoff,
                call,
                caller,
            )
            .await;
        self.handle = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        created?;
        let leftover = self.handle.take();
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
        // The child sampler may run before commit. Its permission request must
        // wait until the corresponding resident identity is actually published.
        handle.permission().hold_child_permissions();
        let gate = Arc::new(CommitGate::new());
        let view = Arc::new(ChildView::new(Arc::clone(&handle.hub().admission)));
        let agent_id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        if self.shared.parent.events.has_processing() {
            let budget = self
                .shared
                .parent
                .events
                .budget()
                .expect("prepared delivery budget");
            // Before any prompt is accepted, freeze the small necessary mapping.
            // Full metadata replaces this Arc at the ordinary source update.
            let minimal = prepare_association(
                &self.shared,
                &self.shared.parent.parent_path,
                &agent_id,
                true,
                None,
                &budget,
                None,
            )
            .map_err(|_| SubagentError::Runtime("child presentation budget exhausted".into()))?;
            *view.presentation.lock().unwrap_or_else(|e| e.into_inner()) = Some(minimal);
        }
        install_child_started_hook(
            handle,
            Arc::clone(&self.shared),
            Arc::clone(&view),
            agent_id.clone(),
        );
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
        let prompt_id = uuid::Uuid::now_v7().to_string();
        if self.preserve_record {
            let id = self.agent_id.as_deref().ok_or(SubagentError::NotFound)?;
            self.reload_notice_workspace = self
                .shared
                .parent
                .events
                .budget()
                .map(|budget| {
                    protocol::ContentWorkspace::reserve_with_items(
                        &budget,
                        1,
                        notice_workspace_bound(id.len(), prompt_id.len(), 0),
                    )
                })
                .transpose()
                .map_err(|_| SubagentError::Runtime("content budget exceeded".into()))?;
        }
        let submitted = handle
            .submit_prompt_with_id(prompt_id, prompt_text)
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
        {
            let mut state = self.lock_state();
            let record = state
                .records
                .get_mut(self.agent_id.as_ref().ok_or(SubagentError::NotFound)?)
                .ok_or(SubagentError::NotFound)?;
            record.replace_legacy_submission(submission_id.clone());
            record.clear_notice_summary();
            let record = &mut record.record;
            record.snapshot.status = SubagentStatus::Pending;
            record.snapshot.result_truncated = false;
            record.snapshot.task_line = task_line;
            record.snapshot.segment_started_at = Some(started.clone());
            record.snapshot.activity_name = None;
            record.snapshot.activity_summary = None;
            record.snapshot.follow_up = follow_up;
            record.updated_at = started;
            self.shared.store.write_record(record)?;
        }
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
                .map(|entry| entry.record.clone())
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
        let child_permission = handle.permission();
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let generation_changed = state.generation != generation;
            let already_resident = state.runtimes.contains_key(&id);
            if generation_changed || already_resident {
                let current = state.records.get(&id).map(|entry| entry.record.clone());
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
                guard.disarm(&mut state);
            }
            if let Some(config) = self.config.clone() {
                state.configs.insert(id.clone(), config);
            }
            state.records.insert(id.clone(), running.clone().into());
            state.runtimes.insert(
                id.clone(),
                Resident {
                    handle: Some(handle),
                    events: Some(events),
                    events_stop,
                    cmd,
                    view,
                    stop_rx: None,
                    stop_tx: None,
                    stop_failed: None,
                    discard_record: false,
                },
            );
            trim_record_cache(&mut state);
            self.committed = true;
        }
        // Resident supervision now owns terminal publication for this segment.
        self.reload_notice_workspace.take();
        if let Some(gate) = commit_gate {
            gate.open();
        }
        child_permission.release_child_permissions();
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
            mutate(&mut record.record);
            record.record.clone()
        };
        self.shared.store.write_record(&record)
    }

    async fn cleanup(&mut self, rollback_taint: bool) {
        if let Some(task) = self.drain.take() {
            task.abort();
            if let Err(error) = task.await {
                if !error.is_cancelled() {
                    self.report_cleanup_failure(SubagentError::Runtime(format!(
                        "uncommitted child event consumer: {error}"
                    )));
                }
            }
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
            let id = self
                .agent_id
                .as_ref()
                .expect("tracked child identity")
                .clone();
            // The original external Attempt retains SlotGuard and LiveGuard;
            // only the actual handle/stop receipt is registered in runtimes.
            // A failed stop remains reachable to parent close without a state
            // -> Attempt -> state ownership cycle or a second registry.
            loop {
                let occupied = self.lock_state().runtimes.contains_key(&id);
                if !occupied {
                    break;
                }
                let (_, receipt) = begin_stop(&self.shared, id.clone()).await;
                self.wait_cleanup_receipt(&id, receipt).await;
                untrack(&self.shared, &id);
            }
            let cmd = handle.command_sender();
            let view = self
                .child_view
                .take()
                .unwrap_or_else(|| Arc::new(ChildView::new(handle.hub().admission.clone())));
            let events_stop = self.events_stop.take().unwrap_or_default();
            self.lock_state().runtimes.insert(
                id.clone(),
                Resident {
                    handle: Some(handle),
                    events: None,
                    events_stop,
                    cmd,
                    view,
                    stop_rx: None,
                    stop_tx: None,
                    stop_failed: None,
                    discard_record: !self.preserve_record,
                },
            );
            let (_, receipt) = begin_stop(&self.shared, id.clone()).await;
            self.wait_cleanup_receipt(&id, receipt).await;
            untrack(&self.shared, &id); // Physical retirement is distinct from diagnostic consumption.
        }
        // Accept already wrote the prompt into the child log. Dropping the
        // uncommitted runtime must not leave the previous Completed row.
        if self.preserve_record && self.accepted && !self.committed {
            self.park_spawn_gate(SpawnPause::ReloadStoppedBeforeCancelledNotice)
                .await;
            self.record_cancelled_reload().await;
        }
        if let Some(id) = self.agent_id.clone() {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.loading.remove(&id);
            let diagnostic_pending = state
                .runtimes
                .get(&id)
                .is_some_and(Resident::pending_diagnostics);
            if !self.preserve_record && !diagnostic_pending {
                if state.records.remove(&id).is_some() {
                    state.disk_total = state.disk_total.saturating_sub(1);
                }
                state.configs.remove(&id);
                trim_record_cache(&mut state);
                drop(state);
                let _ = self.shared.store.remove_record(&id);
            } else {
                if !self.preserve_record {
                    if let Some(record) = state.records.get_mut(&id) {
                        record.record.snapshot.status = SubagentStatus::Cancelled;
                        record.record.snapshot.resident = false;
                        record.record.resident = false;
                        record.record.snapshot.reloadable = false;
                        record.record.reloadable = false;
                    }
                }
                trim_record_cache(&mut state);
            }
        }
        self.guard.take();
        if rollback_taint {
            self.rollback_unaccepted_taint().await;
        }
    }

    async fn rollback_unaccepted_taint(&mut self) {
        if self.pinned && !self.accepted {
            let shared = Arc::clone(&self.shared);
            let _lock = shared.taint_lock.lock().await;
            let (action, other_open) = {
                let mut state = self.lock_state();
                // This original guard still pays for its physical slot. Only
                // a proven pre-submit cancel excludes it from taint ownership.
                if let Some(guard) = self.guard.as_ref() {
                    guard.cancel_before_submit(&mut state);
                }
                let action = match self.checkpoint_id {
                    Some(id) => state.taint.release_kept(id),
                    None => state.taint.discard_pending(None),
                };
                let other_open =
                    state.resident > 0 || state.reserved > state.cancelled_before_submit;
                (action, other_open)
            };
            self.pinned = false;
            if other_open {
                return;
            }
            if let PinRollback::Clear { preserve } = action {
                let _ = shared.parent.rollback_mark(preserve).await;
            }
        }
    }

    async fn wait_cleanup_receipt(&mut self, id: &str, receipt: StopWait) {
        let mut receipt = match receipt {
            // This detached cleanup owner follows actual subsequent retries; it
            // separately reports first_error before allowing its physical exit.
            StopWait::Watch(ticket) => ticket.receipt,
            StopWait::Ready(Ok(())) => return,
            StopWait::Ready(Err(error)) => {
                self.report_cleanup_failure(error);
                // An unconfirmed owner cannot be retired merely because no
                // receipt can be observed. Keep it for bounded parent diagnosis.
                std::future::pending::<()>().await;
                unreachable!()
            }
        };
        let mut retried_on_exit = false;
        loop {
            let snapshot = receipt.borrow_and_update().clone();
            if let Some(error) = &snapshot.first_error {
                self.report_cleanup_failure(error.error.clone());
            }
            match snapshot.result {
                Some(Ok(())) => return,
                Some(Err(error)) => {
                    self.report_cleanup_failure(error.error.clone());
                    if self.shared.lifetime.is_cancelled() && !retried_on_exit {
                        retried_on_exit = true;
                        let _ = begin_stop(&self.shared, id.to_owned()).await;
                        continue;
                    }
                }
                None => {}
            }
            if !retried_on_exit && receipt.borrow().result.as_ref().is_some_and(Result::is_err) {
                tokio::select! {
                    changed = receipt.changed() => {
                        if changed.is_err() { std::future::pending::<()>().await; }
                    }
                    _ = self.shared.lifetime.cancelled() => {
                        retried_on_exit = true;
                        let _ = begin_stop(&self.shared, id.to_owned()).await;
                    }
                }
            } else if receipt.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The accepted reload never became resident. Record the cancelled segment
    /// and keep the row, but do not offer it for another reload.
    async fn record_cancelled_reload(&self) {
        let Some(id) = self.agent_id.as_deref() else {
            return;
        };
        let shared = Arc::clone(&self.shared);
        let workspace = self.reload_notice_workspace.clone();
        let prepared = {
            let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let submission = self.accepted_submission.as_deref().or_else(|| {
                state
                    .records
                    .get(id)
                    .and_then(|record| record.snapshot.submission_id.as_deref())
            });
            let Some(submission) = submission else {
                return;
            };
            RetryNoticeDraft::prepare(
                id,
                submission,
                CANCELLED_BODY,
                SubagentNoticeStatus::Cancelled,
                workspace.as_ref(),
            )
            .map(|draft| (workspace, draft))
        };
        let (workspace, draft) = match prepared {
            Ok(prepared) => prepared,
            Err(_) => {
                fail_child_content_budget(&shared, id);
                return;
            }
        };
        loop {
            let notify_shared = Arc::clone(&shared);
            let notify_id = match PaidNoticeText::copy(
                id,
                shared.parent.events.processing_admission(),
                workspace.as_ref(),
            ) {
                Ok(id) => id,
                Err(_) => {
                    fail_child_content_budget(&shared, id);
                    return;
                }
            };
            let notice = match draft.attempt(workspace.as_ref()) {
                Ok(notice) => notice,
                Err(_) => {
                    fail_child_content_budget(&shared, id);
                    return;
                }
            };
            let callback = match crate::session::NoticeCallback::prepare(
                move || {
                    mark_uncommitted_reload_cancelled(&notify_shared, notify_id.as_str());
                },
                workspace.as_ref(),
            ) {
                Ok(callback) => callback,
                Err(_) => {
                    fail_child_content_budget(&shared, id);
                    return;
                }
            };
            let (tx, rx) = oneshot::channel();
            let sent = shared
                .parent
                .cmd_tx
                .send(SessionCommand::AppendSubagentNotice {
                    notice,
                    before_announce: Some(callback),
                    respond_to: tx,
                });
            if sent.is_err() {
                mark_uncommitted_reload_cancelled(&shared, id);
                return;
            }
            match rx.await {
                Ok(Ok(_)) => return,
                Ok(Err(_)) | Err(_) => tokio::time::sleep(NOTICE_RETRY_PAUSE).await,
            }
        }
    }
}

fn install_child_started_hook(
    handle: &SessionHandle,
    shared: Arc<Shared>,
    view: Arc<ChildView>,
    agent: String,
) {
    *handle
        .hub()
        .prompt_started
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(move |prompt_id| {
        let _transition = view.transition.lock().unwrap_or_else(|e| e.into_inner());
        write_child_status(
            &shared,
            &view,
            &agent,
            SubagentStatus::Running,
            Some(prompt_id.to_owned()),
            None,
        );
        emit_subagent_updated(&shared, &agent);
        view.status_notify.notify_waiters();
    }));
}

fn mark_uncommitted_reload_cancelled(shared: &Shared, id: &str) {
    {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.records.get_mut(id) else {
            return;
        };
        let record = &mut entry.record;
        record.snapshot.status = SubagentStatus::Cancelled;
        record.snapshot.follow_up = None;
        record.snapshot.reloadable = false;
        record.snapshot.resident = false;
        record.reloadable = false;
        record.resident = false;
        record.updated_at = utc_now();
        let _ = shared.store.write_record(record);
    }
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
    let record = &mut record.record;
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
    let record = &mut record.record;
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
    let released = gate.release.notified();
    tokio::pin!(released);
    let _ = released.as_mut().enable();
    gate.entered_count.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_waiters();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SubagentError::Cancelled),
        _ = lifetime.cancelled() => Err(SubagentError::ShuttingDown),
        _ = &mut released => Ok(()),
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
        let record = &mut record.record;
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

fn notice_from_outcome<'a>(
    outcome: &'a TurnOutcome,
    partial: &'a str,
) -> Option<(SubagentNoticeStatus, std::borrow::Cow<'a, str>)> {
    match outcome {
        TurnOutcome::Completed { final_text } => Some((
            SubagentNoticeStatus::Completed,
            std::borrow::Cow::Borrowed(final_text),
        )),
        TurnOutcome::Cancelled => {
            if partial.is_empty() {
                Some((
                    SubagentNoticeStatus::Cancelled,
                    std::borrow::Cow::Borrowed(CANCELLED_BODY),
                ))
            } else {
                Some((
                    SubagentNoticeStatus::Cancelled,
                    std::borrow::Cow::Borrowed(partial),
                ))
            }
        }
        TurnOutcome::Error { message } if message == crate::session::SHUTDOWN_TURN_ERROR => None,
        TurnOutcome::Error { message } => Some((
            SubagentNoticeStatus::Failed,
            std::borrow::Cow::Borrowed(message),
        )),
        TurnOutcome::Empty => Some((
            SubagentNoticeStatus::Failed,
            "The model returned an empty response.".into(),
        )),
        TurnOutcome::PermissionDenied => {
            Some((SubagentNoticeStatus::Failed, "Permission denied.".into()))
        }
        TurnOutcome::StationarityEnded => Some((
            SubagentNoticeStatus::Failed,
            "The turn ended after repeated identical steps.".into(),
        )),
        TurnOutcome::MaxTurnsReached { limit } => Some((SubagentNoticeStatus::Failed, {
            use std::fmt::Write;
            let mut text =
                String::with_capacity("The turn reached the maximum of 4294967295 steps.".len());
            write!(&mut text, "The turn reached the maximum of {limit} steps.")
                .expect("String write");
            text.into()
        })),
        TurnOutcome::Steered { .. } => None,
        TurnOutcome::WaitingUser { message, .. } => {
            const PREFIX: &str = "waiting for your reply: ";
            // Keep precisely the prefix cap_notice can retain, plus one scalar
            // to preserve its truncation flag, before allocating the wrapper.
            let mut end = message
                .len()
                .min(MAX_NOTICE_BYTES.saturating_sub(PREFIX.len()));
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            if end < message.len() {
                end += message[end..].chars().next().expect("suffix").len_utf8();
            }
            let mut text = String::with_capacity(PREFIX.len() + end);
            text.push_str(PREFIX);
            text.push_str(&message[..end]);
            Some((SubagentNoticeStatus::Completed, text.into()))
        }
        TurnOutcome::RejectedInteraction { message, .. } => Some((
            SubagentNoticeStatus::Failed,
            std::borrow::Cow::Borrowed(message),
        )),
    }
}

fn aggregate_status(status: SubagentNoticeStatus) -> SubagentStatus {
    match status {
        SubagentNoticeStatus::Completed => SubagentStatus::Completed,
        SubagentNoticeStatus::Failed => SubagentStatus::Failed,
        SubagentNoticeStatus::Cancelled => SubagentStatus::Cancelled,
    }
}

struct RetryNoticeDraft {
    draft: SubagentNoticeDraft,
    _content: Option<protocol::ContentReservation>,
}
impl RetryNoticeDraft {
    fn prepare(
        agent: &str,
        prompt: &str,
        message: &str,
        status: SubagentNoticeStatus,
        workspace: Option<&Arc<protocol::ContentWorkspace>>,
    ) -> Result<Self, protocol::BudgetExceeded> {
        let bytes = agent
            .len()
            .saturating_add(prompt.len())
            .saturating_add(message.len().min(MAX_NOTICE_BYTES));
        let mut content = workspace.map(|space| space.take(0, bytes)).transpose()?;
        let (message, result_truncated) = cap_notice(message);
        let draft = SubagentNoticeDraft {
            agent_id: agent.to_owned(),
            submission_id: prompt.to_owned(),
            status,
            message,
            result_truncated,
        };
        let actual =
            draft.agent_id.capacity() + draft.submission_id.capacity() + draft.message.capacity();
        let content = content
            .as_mut()
            .map(|guard| guard.split(0, actual))
            .transpose()?;
        Ok(Self {
            draft,
            _content: content,
        })
    }
    fn attempt(
        &self,
        workspace: Option<&Arc<protocol::ContentWorkspace>>,
    ) -> Result<protocol::SubagentNoticePayload, protocol::BudgetExceeded> {
        let bytes = self
            .draft
            .agent_id
            .len()
            .saturating_add(self.draft.submission_id.len())
            .saturating_add(self.draft.message.len());
        let content = workspace.map(|space| space.take(1, bytes)).transpose()?;
        Ok(protocol::SubagentNoticePayload {
            draft: self.draft.clone(),
            content,
            workspace: workspace.cloned(),
        })
    }
}

// Exact fixed JSON syntax plus the longest status and 20-digit u64 receipt.
const NOTICE_JSON_FIXED_BYTES: usize = b"{\"type\":\"subagent_notice\",\"notice_seq\":18446744073709551615,\"agent_id\":\"\",\"status\":\"cancelled\",\"submission_id\":\"\",\"message\":\"\",\"result_truncated\":false}\n".len();

fn notice_wrapper_bound(outcome: &TurnOutcome) -> usize {
    match outcome {
        TurnOutcome::WaitingUser { message, .. } => {
            ("waiting for your reply: ".len() + message.len()).min(MAX_NOTICE_BYTES + 4)
        }
        TurnOutcome::MaxTurnsReached { .. } => {
            "The turn reached the maximum of 4294967295 steps.".len()
        }
        _ => 0,
    }
}

struct PaidNoticeText {
    text: String,
    owner: crate::EventRetainedOwner,
}
impl PaidNoticeText {
    // A method call captures this entire owner together with its actual String,
    // rather than Rust's disjoint capture of only the `text` field.
    fn as_str(&self) -> &str {
        &self.text
    }

    fn copy(
        text: &str,
        admission: Option<Arc<crate::EventProcessingAdmission>>,
        workspace: Option<&Arc<protocol::ContentWorkspace>>,
    ) -> Result<Self, protocol::BudgetExceeded> {
        let mut owner = crate::EventRetainedOwner::new(admission);
        owner.prepare_storage_from(text.len(), workspace)?;
        let text = text.to_owned();
        owner.replace(text.capacity());
        Ok(Self { text, owner })
    }
}

struct NoticeCallbackFields {
    agent: PaidNoticeText,
    prompt: PaidNoticeText,
    live_prompt: PaidNoticeText,
    summary: PaidNoticeText,
    truncated: bool,
}

struct NoticeSettlement {
    shared: Arc<Shared>,
    view: Arc<ChildView>,
    fields: NoticeCallbackFields,
    status: SubagentNoticeStatus,
    before_start: bool,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    source: Option<Arc<crate::PresentationSource>>,
}
impl NoticeSettlement {
    fn settle(self) {
        settle_paid_notice(
            &self.shared,
            &self.view,
            self.fields,
            self.status,
            self.before_start,
            SettlementFunding {
                workspace: self.workspace.as_ref(),
                source: self.source.as_ref(),
            },
        );
    }
}

fn settle_paid_notice(
    shared: &Shared,
    view: &ChildView,
    fields: NoticeCallbackFields,
    status: SubagentNoticeStatus,
    before_start: bool,
    funding: SettlementFunding<'_>,
) {
    let _transition = view.transition.lock().unwrap_or_else(|e| e.into_inner());
    let current = if before_start {
        view.admission.inspect_running_prompt_id(|id| id.is_none())
            && view
                .shown_segment
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                == Some(fields.prompt.text.as_str())
    } else {
        segment_still_current(view, &fields.prompt.text)
    };
    if current {
        let status = if view.admission.queued_pending() {
            SubagentStatus::Running
        } else {
            aggregate_status(status)
        };
        let NoticeCallbackFields {
            agent,
            prompt,
            live_prompt,
            summary,
            truncated,
        } = fields;
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            view.set_notice_submission(live_prompt);
            *view.live_status.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
            if let Some(entry) = state
                .records
                .get_mut(&agent.text)
                .filter(|entry| entry.resident)
            {
                entry.set_notice_fields(prompt, summary, truncated);
                let record = &mut entry.record;
                record.snapshot.status = status;
                if status_is_terminal(status) {
                    record.snapshot.follow_up = None;
                }
                record.resident = true;
                record.reloadable = true;
                record.snapshot.resident = true;
                record.snapshot.reloadable = true;
                record.updated_at = utc_now();
                // Persist by borrow: no full-record deep copy in this chain.
                let _ = shared.store.write_record(record);
            }
        }
        emit_subagent_terminal(shared, &agent.text, funding.workspace, funding.source);
    }
    view.terminal_seq.fetch_add(1, Ordering::SeqCst);
    view.status_notify.notify_waiters();
}

struct SettlementFunding<'a> {
    workspace: Option<&'a Arc<protocol::ContentWorkspace>>,
    source: Option<&'a Arc<crate::PresentationSource>>,
}

#[cfg(test)]
fn settle_segment_status(
    shared: &Shared,
    view: &ChildView,
    agent_id: &str,
    prompt_id: &str,
    status: SubagentNoticeStatus,
    summary: Option<(String, bool)>,
    funding: SettlementFunding<'_>,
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
        emit_subagent_terminal(shared, agent_id, funding.workspace, funding.source);
    }
    view.terminal_seq.fetch_add(1, Ordering::SeqCst);
    view.status_notify.notify_waiters();
}

fn segment_still_current(view: &ChildView, prompt_id: &str) -> bool {
    if view
        .admission
        .inspect_running_prompt_id(|id| id.is_some_and(|id| id != prompt_id))
    {
        return false;
    }
    let published = view
        .live_submission
        .lock()
        .unwrap_or_else(|e| e.into_inner());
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
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.stopping.contains(agent_id) && !status_is_terminal(status) {
        let Some(submission_id) = submission_id else {
            return;
        };
        view.set_submission(submission_id.clone());
        let Some(entry) = state
            .records
            .get_mut(agent_id)
            .filter(|entry| entry.resident)
        else {
            return;
        };
        entry.replace_legacy_submission(submission_id);
        entry.record.updated_at = utc_now();
        let _ = shared.store.write_record(&entry.record);
    } else {
        let Some(entry) = state
            .records
            .get_mut(agent_id)
            .filter(|entry| entry.resident)
        else {
            view.set_live(status, submission_id);
            return;
        };
        view.set_live(status, submission_id.clone());
        if let Some(submission_id) = submission_id {
            entry.replace_legacy_submission(submission_id);
        }
        if let Some((message, truncated)) = summary {
            entry.replace_legacy_summary(message, truncated);
        }
        let record = &mut entry.record;
        record.snapshot.status = status;
        if status_is_terminal(status) {
            record.snapshot.follow_up = None;
        }
        record.resident = true;
        record.reloadable = true;
        record.snapshot.resident = true;
        record.snapshot.reloadable = true;
        record.updated_at = utc_now();
        let _ = shared.store.write_record(record);
    }
}

#[cfg(test)]
fn settle_before_start_status(
    shared: &Shared,
    view: &ChildView,
    agent_id: &str,
    prompt_id: &str,
    status: SubagentNoticeStatus,
    summary: Option<(String, bool)>,
    funding: SettlementFunding<'_>,
) {
    let _transition = view.transition.lock().unwrap_or_else(|e| e.into_inner());
    // Only the latest accepted segment can replace an older completed segment.
    // An active actor turn always wins, even when a queued cancellation arrives.
    if view.admission.running_prompt_id().is_none()
        && view
            .shown_segment
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            == Some(prompt_id)
    {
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
            Some(prompt_id.to_owned()),
            summary,
        );
        emit_subagent_terminal(shared, agent_id, funding.workspace, funding.source);
    }
    view.terminal_seq.fetch_add(1, Ordering::SeqCst);
    view.status_notify.notify_waiters();
}

async fn publish_parent_notice_kind(
    shared: Arc<Shared>,
    view: Arc<ChildView>,
    payload: protocol::SubagentNoticePayload,
    before_start: bool,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
) -> Result<(), NoticeSend> {
    let source = shared
        .parent
        .events
        .prepare_notice_source(workspace.as_ref())
        .map_err(|_| NoticeSend::Rejected)?;
    let admission = shared.parent.events.processing_admission();
    let copy = |text: &str| {
        PaidNoticeText::copy(text, admission.clone(), workspace.as_ref())
            .map_err(|_| NoticeSend::Rejected)
    };
    let draft = &payload.draft;
    let status = draft.status;
    let fields = NoticeCallbackFields {
        agent: copy(&draft.agent_id)?,
        prompt: copy(&draft.submission_id)?,
        live_prompt: copy(&draft.submission_id)?,
        summary: copy(&draft.message)?,
        truncated: draft.result_truncated,
    };
    let settlement = NoticeSettlement {
        shared: shared.clone(),
        view,
        fields,
        status,
        before_start,
        workspace: workspace.clone(),
        source,
    };
    let callback = move || settlement.settle();
    // One whole settlement is the sole capture, including alignment. This is
    // the exact fixed-toolchain Box allocation prepaid by the source bound.
    assert_eq!(
        std::mem::size_of_val(&callback),
        std::mem::size_of::<NoticeSettlement>()
    );
    let callback = crate::session::NoticeCallback::prepare(callback, workspace.as_ref())
        .map_err(|_| NoticeSend::Rejected)?;
    let (tx, rx) = oneshot::channel();
    shared
        .parent
        .cmd_tx
        .send(SessionCommand::AppendSubagentNotice {
            notice: payload,
            before_announce: Some(callback),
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

// Each key has one fixed allocation. A BTreeSet's node capacity is not a
// public bound; this membership-only list instead prepays the exact Box and
// String before construction. Duplicate lookup borrows the original key.
#[derive(Default)]
struct NoticedPrompts {
    head: Option<Box<NoticedPrompt>>,
    admission: Option<Arc<crate::EventProcessingAdmission>>,
}
struct NoticedPrompt {
    id: String,
    settled: Option<NoticeProjection>,
    next: Option<Box<NoticedPrompt>>,
    _owner: crate::EventRetainedOwner,
}
struct NoticeProjection {
    // Reuse the actual paid immutable source. This is an Arc clone, not another
    // owner of independently copied identity strings.
    source: Option<Arc<crate::PresentationSource>>,
    before_start: bool,
    outcome: std::mem::Discriminant<TurnOutcome>,
}
impl NoticeProjection {
    fn matches(&self, other: &Self) -> bool {
        self.before_start == other.before_start
            && self.outcome == other.outcome
            && match (&self.source, &other.source) {
                (Some(left), Some(right)) => {
                    left.display_source() == right.display_source()
                        && left.generation() == right.generation()
                }
                (None, None) => true,
                _ => false,
            }
    }
}
impl NoticedPrompts {
    fn find(&self, id: &str) -> Option<&NoticedPrompt> {
        let mut node = self.head.as_deref();
        while let Some(entry) = node {
            if entry.id == id {
                return Some(entry);
            }
            node = entry.next.as_deref();
        }
        None
    }
    fn insert(
        &mut self,
        id: &str,
        workspace: Option<&Arc<protocol::ContentWorkspace>>,
    ) -> Result<bool, protocol::BudgetExceeded> {
        if self.find(id).is_some() {
            return Ok(false);
        }
        let bytes = std::mem::size_of::<NoticedPrompt>().saturating_add(id.len());
        let mut owner = crate::EventRetainedOwner::new(self.admission.clone());
        owner.prepare_storage_from(bytes, workspace)?;
        let id = id.to_owned();
        let bytes = std::mem::size_of::<NoticedPrompt>().saturating_add(id.capacity());
        let entry = Box::new(NoticedPrompt {
            id,
            settled: None,
            next: self.head.take(),
            _owner: owner,
        });
        self.head = Some(entry);
        self.head
            .as_mut()
            .expect("inserted notice")
            ._owner
            .replace(bytes);
        Ok(true)
    }
    fn mark_settled(&mut self, id: &str, projection: NoticeProjection) {
        let mut node = self.head.as_deref_mut();
        while let Some(entry) = node {
            if entry.id == id {
                entry.settled = Some(projection);
                return;
            }
            node = entry.next.as_deref_mut();
        }
    }
}
impl Drop for NoticedPrompts {
    fn drop(&mut self) {
        // Do not recurse through an arbitrarily long session's noticed keys.
        while let Some(mut entry) = self.head.take() {
            self.head = entry.next.take();
            let owner = std::mem::take(&mut entry._owner);
            drop(entry);
            drop(owner);
        }
    }
}

/// Independent supervisor storage created by this source, before any copy.
/// Ancestors handle an outer SubagentTranscript and do not duplicate this state.
pub(crate) fn supervisor_storage_bound(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::TextDelta { text } if !text.is_empty() => MAX_NOTICE_BYTES + 4,
        SessionEvent::TurnEnded { prompt_id, .. }
        | SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } => {
            std::mem::size_of::<NoticedPrompt>().saturating_add(prompt_id.len())
        }
        _ => 0,
    }
}

pub(crate) fn supervisor_notice_bound(event: &SessionEvent, agent: &str) -> usize {
    let (prompt, outcome) = match event {
        SessionEvent::TurnEnded { prompt_id, outcome }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => (prompt_id, outcome),
        _ => return 0,
    };
    notice_workspace_bound(agent.len(), prompt.len(), notice_wrapper_bound(outcome))
}

pub(crate) fn notice_workspace_bound(agent: usize, prompt: usize, wrapper: usize) -> usize {
    let draft = agent
        .saturating_add(prompt)
        .saturating_add(MAX_NOTICE_BYTES);
    wrapper
        .saturating_add(2 * draft) // original retry copy + actual native attempt
        .saturating_add(agent + 2 * prompt + MAX_NOTICE_BYTES) // four callback String copies
        .saturating_add(std::mem::size_of::<NoticeSettlement>()) // actual callback Box
        .saturating_add(agent) // parent actor announcement key
        .saturating_add(chat::native_history_growth_bytes())
        .saturating_add(6 * draft + NOTICE_JSON_FIXED_BYTES)
}

fn append_partial_notice(
    partial: &mut String,
    text: &str,
    owner: &mut crate::EventRetainedOwner,
    workspace: Option<&Arc<protocol::ContentWorkspace>>,
) -> Result<(), protocol::BudgetExceeded> {
    // Retain the exact visible prefix and at most one complete scalar past the
    // cap. Full text has already been mirrored, with its real receipt above.
    if partial.len() > MAX_NOTICE_BYTES || text.is_empty() {
        return Ok(());
    }
    let mut end = text
        .len()
        .min(MAX_NOTICE_BYTES.saturating_sub(partial.len()));
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end < text.len() {
        end += text[end..].chars().next().expect("suffix").len_utf8();
    }
    let target = partial.len().saturating_add(end);
    if target > partial.capacity() {
        // Both old and replacement storage are live until this swap completes.
        owner.prepare_storage_from(target, workspace)?;
        let mut replacement = String::with_capacity(target);
        replacement.push_str(partial);
        replacement.push_str(&text[..end]);
        *partial = replacement;
        owner.replace(partial.capacity());
    } else {
        partial.push_str(&text[..end]);
    }
    Ok(())
}

// Buffered child events have not yet been forwarded. If supervision ends
// before consuming one, settle only its definitely unforwarded terminal.
struct UnforwardedChildEvent(Option<SessionEvent>);
impl Drop for UnforwardedChildEvent {
    fn drop(&mut self) {
        if let Some(event) = &self.0 {
            crate::session::discard_unforwarded_terminal(event);
        }
    }
}

async fn supervise_child(
    shared: Arc<Shared>,
    agent_id: String,
    mut events: SessionEventReceiver,
    gate: Arc<CommitGate>,
    view: Arc<ChildView>,
    stop: CancellationToken,
) {
    events.discard_unforwarded_child_terminals_on_drop();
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
                    Some(event) => buffered.push((UnforwardedChildEvent(Some(event)), events.last_source(), events.processing_workspace(events.last_write_token()), events.processing_presentation(events.last_write_token()))),
                    None => return,
                }
            }
            _ = &mut notified => {}
        }
    }
    let admission = events.processing_admission();
    let mut partial_owner = crate::EventRetainedOwner::new(admission.clone());
    let mut partial = String::new();
    let mut noticed = NoticedPrompts {
        admission,
        head: None,
    };
    for (mut queued, source, workspace, presentation) in buffered {
        let event = queued.0.take().expect("buffered event");
        let event = match event {
            SessionEvent::OutputBarrier { receipt } => {
                drop((source, workspace, presentation));
                events.finish_write();
                receipt.confirm();
                continue;
            }
            event => event,
        };
        if !apply_child_event_with_workspace(
            &shared,
            &agent_id,
            &view,
            &mut partial,
            &mut noticed,
            &mut partial_owner,
            ChildEventPacket {
                event,
                source,
                workspace,
                presentation,
            },
        )
        .await
        {
            return;
        }
        events.finish_write();
    }
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                while let Ok(event) = events.try_recv() {
                    let event = match event {
                        SessionEvent::OutputBarrier { receipt } => {
                            events.finish_write();
                            receipt.confirm();
                            continue;
                        }
                        event => event,
                    };
                    let packet = ChildEventPacket { event, source: events.last_source(),
                        workspace: events.processing_workspace(events.last_write_token()),
                        presentation: events.processing_presentation(events.last_write_token()) };
                    if !apply_child_event_with_workspace(&shared, &agent_id, &view, &mut partial, &mut noticed, &mut partial_owner, packet).await { return; } events.finish_write();
                }
                return;
            }
            event = events.recv() => {
                match event {
                    Some(event) => {
                        let event = match event {
                            SessionEvent::OutputBarrier { receipt } => {
                                events.finish_write();
                                receipt.confirm();
                                continue;
                            }
                            event => event,
                        };
                        let written=apply_child_event_with_workspace(
                            &shared,
                            &agent_id,
                            &view,
                            &mut partial,
                            &mut noticed,
                            &mut partial_owner,
                            ChildEventPacket { event, source: events.last_source(),
                                workspace: events.processing_workspace(events.last_write_token()),
                                presentation: events.processing_presentation(events.last_write_token()) },
                        )
                        .await;
                        if !written{return}events.finish_write();
                    }
                    None => return,
                }
            }
        }
    }
}

#[cfg(test)]
async fn apply_child_event(
    shared: &Arc<Shared>,
    agent_id: &str,
    view: &Arc<ChildView>,
    partial: &mut String,
    noticed: &mut NoticedPrompts,
    event: SessionEvent,
    source: Option<Arc<crate::PresentationSource>>,
) -> bool {
    apply_child_event_with_workspace(
        shared,
        agent_id,
        view,
        partial,
        noticed,
        &mut crate::EventRetainedOwner::default(),
        ChildEventPacket {
            event,
            source,
            workspace: None,
            presentation: None,
        },
    )
    .await
}

struct ChildEventPacket {
    event: SessionEvent,
    source: Option<Arc<crate::PresentationSource>>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    presentation: Option<Arc<crate::EventPresentation>>,
}

async fn apply_child_event_with_workspace(
    shared: &Arc<Shared>,
    agent_id: &str,
    view: &Arc<ChildView>,
    partial: &mut String,
    noticed: &mut NoticedPrompts,
    partial_owner: &mut crate::EventRetainedOwner,
    packet: ChildEventPacket,
) -> bool {
    let ChildEventPacket {
        event,
        source,
        workspace,
        presentation,
    } = packet;
    if let SessionEvent::ForkBarrier { done } = &event {
        if let Some(done) = done.lock().expect("fork barrier").take() {
            let _ = done.send(());
        }
        return true;
    }
    // Only an already settled terminal may skip another wire projection. The
    // current receiver still retires this duplicate's own source token.
    let projection = match &event {
        SessionEvent::TurnEnded { prompt_id, outcome }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => {
            let projection = NoticeProjection {
                source: source.clone(),
                before_start: matches!(&event, SessionEvent::PromptCompletedBeforeStart { .. }),
                outcome: std::mem::discriminant(outcome),
            };
            if noticed
                .find(prompt_id)
                .and_then(|entry| entry.settled.as_ref())
                .is_some_and(|settled| settled.matches(&projection))
            {
                // A separately accepted duplicate can carry a fresh, already
                // paid Arc with the same immutable identity. Replace the old
                // marker so it cannot keep a second obsolete source alive.
                noticed.mark_settled(prompt_id, projection);
                return true;
            }
            Some(projection)
        }
        _ => None,
    };
    // The snapshot gate below can drop a tool. The mirror is the child stream.
    if !mirror_child_display(
        shared,
        agent_id,
        &event,
        source.as_ref(),
        workspace.clone(),
        presentation,
    )
    .await
    {
        return false;
    }
    let before_start = matches!(&event, SessionEvent::PromptCompletedBeforeStart { .. });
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
            if append_partial_notice(partial, &text, partial_owner, workspace.as_ref()).is_err() {
                fail_child_content_budget(shared, agent_id);
                return false;
            }
        }
        SessionEvent::TurnEnded { prompt_id, outcome }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => {
            if matches!(
                &outcome,
                TurnOutcome::Error { message } if message == crate::session::SHUTDOWN_TURN_ERROR
            ) {
                mark_unfinished_stop(shared, view, agent_id);
                return true;
            }
            let wrapper_owner = match workspace
                .as_ref()
                .map(|space| space.take(0, notice_wrapper_bound(&outcome)))
                .transpose()
            {
                Ok(owner) => owner,
                Err(_) => {
                    fail_child_content_budget(shared, agent_id);
                    return false;
                }
            };
            let Some((status, message)) =
                notice_from_outcome(&outcome, if before_start { "" } else { partial })
            else {
                return true;
            };
            match noticed.insert(&prompt_id, workspace.as_ref()) {
                Ok(true) => {}
                Ok(false) => {
                    // Native notices remain unique by prompt, as before. A new
                    // source still gets its own confirmed mirror, then becomes
                    // the existing node's latest settled projection marker.
                    if noticed
                        .find(&prompt_id)
                        .is_some_and(|entry| entry.settled.is_some())
                    {
                        noticed.mark_settled(&prompt_id, projection.expect("terminal projection"));
                    }
                    return true;
                }
                Err(_) => {
                    fail_child_content_budget(shared, agent_id);
                    return false;
                }
            }
            let draft = match RetryNoticeDraft::prepare(
                agent_id,
                &prompt_id,
                &message,
                status,
                workspace.as_ref(),
            ) {
                Ok(draft) => draft,
                Err(_) => {
                    fail_child_content_budget(shared, agent_id);
                    return false;
                }
            };
            drop(message);
            drop(wrapper_owner);
            loop {
                let attempt = match draft.attempt(workspace.as_ref()) {
                    Ok(attempt) => attempt,
                    Err(_) => {
                        fail_child_content_budget(shared, agent_id);
                        return false;
                    }
                };
                match publish_parent_notice_kind(
                    Arc::clone(shared),
                    Arc::clone(view),
                    attempt,
                    before_start,
                    workspace.clone(),
                )
                .await
                {
                    Ok(()) => break,
                    Err(NoticeSend::Closed) => return true,
                    Err(NoticeSend::Rejected) => {
                        tokio::time::sleep(NOTICE_RETRY_PAUSE).await;
                    }
                }
            }
            noticed.mark_settled(&prompt_id, projection.expect("terminal projection"));
            if !before_start {
                partial.clear();
            }
            if !before_start && source.is_some() {
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(runtime) = state.runtimes.get(agent_id) {
                    let _ = runtime.cmd.send(SessionCommand::ReleaseTurn { prompt_id });
                }
            }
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
                return true;
            }
            record_child_activity(shared, agent_id, name, summary);
            emit_subagent_updated(shared, agent_id);
        }
        _ => {}
    }
    true
}

async fn mirror_child_display(
    shared: &Arc<Shared>,
    agent_id: &str,
    event: &SessionEvent,
    source: Option<&Arc<crate::PresentationSource>>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    presentation: Option<Arc<crate::EventPresentation>>,
) -> bool {
    if !mirrored_child_event(event) {
        return true;
    }
    let outer_charge = if let Some(workspace) = &workspace {
        let source_ids = source.map_or(0, |snapshot| {
            let source = snapshot.display_source();
            source
                .owner
                .session_id
                .len()
                .saturating_add(source.owner.executor_id.as_ref().map_or(0, String::len))
                .saturating_add(source.owner.turn_id.as_ref().map_or(0, String::len))
        });
        let bytes = crate::session::event_payload_bytes(event)
            .saturating_add(std::mem::size_of::<SessionEvent>())
            .saturating_add(agent_id.len())
            .saturating_add(source_ids);
        match workspace.take(1, bytes) {
            Ok(guard) => Some(guard),
            Err(_) => return false,
        }
    } else {
        None
    };
    let (written, receipt) = if source.is_some() {
        let (tx, rx) = crate::SubagentWriteReceipt::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let outer = SessionEvent::SubagentTranscript {
        written,
        source: source.map(|s| s.display_source().clone()),
        generation: source.map_or(0, |s| s.generation()),
        agent_id: agent_id.into(),
        event: Box::new(event.clone()),
    };
    {
        let mut failure = None;
        let sent = match (workspace, outer_charge) {
            (Some(workspace), Some(guard)) => shared.parent.events.send_prepaid_with_presentation(
                outer,
                workspace,
                guard,
                presentation,
                None,
                &mut failure,
            ),
            _ => shared
                .parent
                .events
                .send(outer)
                .map_err(|error| error.store(&mut failure)),
        };
        match sent {
            Ok(()) => {}
            Err(error) if error.is_budget() => {
                fail_child_content_budget(shared, agent_id);
                return true;
            }
            Err(_) => return false,
        }
    }
    let Some(receipt) = receipt else { return true };
    let status = tokio::select! {biased;_ = shared.lifetime.cancelled()=>return false,result=receipt=>result.unwrap_or(crate::SubagentWriteStatus::Unconfirmed)};
    match status {
        crate::SubagentWriteStatus::Written | crate::SubagentWriteStatus::Discarded => true,
        crate::SubagentWriteStatus::Unconfirmed => {
            shared.lifetime.cancelled().await;
            false
        }
    }
}

fn fail_child_content_budget(shared: &Shared, agent_id: &str) {
    let cmd = {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(resident) = state.runtimes.get(agent_id) else {
            return;
        };
        if let Some(handle) = resident.handle.as_ref() {
            handle.cancel_immediate_turn();
            if let Some(events) = handle.event_sender() {
                events.note_budget_failure();
            }
        }
        resident.cmd.clone()
    };
    let (tx, _rx) = oneshot::channel();
    let _ = cmd.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: true,
        respond_to: tx,
    });
}

pub(crate) fn mirrored_child_event(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::DisplayStarted { .. }
            | SessionEvent::ToolOutputDelta { .. }
            | SessionEvent::ToolOutputBytes { .. }
            | SessionEvent::ToolPhaseChanged { .. }
            | SessionEvent::SubagentUpdated { .. }
            | SessionEvent::SubagentStatusChanged { .. }
            | SessionEvent::SubagentTranscript { .. }
            | SessionEvent::PromptStarted { .. }
            | SessionEvent::TextDelta { .. }
            | SessionEvent::ReasoningDelta { .. }
            | SessionEvent::ToolCallPrepared { .. }
            | SessionEvent::ToolStarted { .. }
            | SessionEvent::ToolTerminalAvailable { .. }
            | SessionEvent::ToolFinished { .. }
            | SessionEvent::TurnEnded { .. }
    )
}

fn transcript_unavailable() -> SubagentError {
    SubagentError::Persistence("transcript unavailable".into())
}

/// Highest header `chat` currently accepts. A newer header is damaged.
const TRANSCRIPT_SCHEMA_VERSION: u32 = 3;
const TRANSCRIPT_LINE_MAX: usize = 16 * 1024 * 1024;

fn read_transcript_file(store: &Path, path: &Path) -> Result<Vec<ConversationItem>, SubagentError> {
    let checked = checked_transcript_path(store, path)?;
    let file = std::fs::File::open(&checked).map_err(|_| transcript_unavailable())?;
    read_transcript(std::io::BufReader::new(file))
}

fn read_transcript(
    mut reader: impl std::io::BufRead,
) -> Result<Vec<ConversationItem>, SubagentError> {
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
                if version > TRANSCRIPT_SCHEMA_VERSION {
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

async fn wait_live_drained(shared: &Shared, started: Instant) -> Result<(), &'static str> {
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
            return Err("in-flight subagent attempt did not finish");
        }
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep(remaining) => {
                if shared.live.load(Ordering::SeqCst) == 0 {
                    return Ok(());
                }
                return Err("in-flight subagent attempt did not finish");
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
                .into_result()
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
            let record = &mut record.record;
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
            state.records.insert(id.to_string(), record.into());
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
        let Some((id, guard)) = candidate else {
            return Err(SubagentError::CapacityExceeded);
        };
        if !unload_if_still_idle(shared, &id, guard, call, caller).await? {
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

fn oldest_idle(shared: &Shared) -> Option<(String, tokio::sync::OwnedMutexGuard<()>)> {
    let state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut best: Option<((String, String), tokio::sync::OwnedMutexGuard<()>)> = None;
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
            Some((current, _)) => key < *current,
        };
        if replace {
            // An in-flight accept owns this same mutex even before actor
            // admission changes. Skip it without waiting and keep the chosen
            // peer's guard through the final idle check and stop initiation.
            if let Ok(guard) = agent_mutex(shared, id).try_lock_owned() {
                best = Some((key, guard));
            }
        }
    }
    best.map(|((_, id), guard)| (id, guard))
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
    guard: tokio::sync::OwnedMutexGuard<()>,
    call: &CancellationToken,
    caller: &CancellationToken,
) -> Result<bool, SubagentError> {
    if let Some(err) = attempt_cancelled(call, caller, &shared.lifetime) {
        return Err(err);
    }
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
        StopBudget::Ready(Err(error)) => Err(error.into_native()),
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
    Ready(tools::OwnedSubagentResult<()>),
    TimedOut(StopTicket),
    Cancelled(StopTicket),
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
        if let Some(result) = rx.result() {
            return StopBudget::Ready(result);
        }
        tokio::select! {
            biased;
            _ = call.cancelled() => return StopBudget::Cancelled(rx),
            _ = caller.cancelled() => return StopBudget::Cancelled(rx),
            _ = lifetime.cancelled() => return StopBudget::Cancelled(rx),
            _ = &mut sleep => {
                if let Some(result) = rx.result() {
                    return StopBudget::Ready(result);
                }
                return StopBudget::TimedOut(rx);
            }
            changed = rx.changed() => {
                if changed.is_err() {
                    return StopBudget::Ready(Err(tools::OwnedSubagentError::StaticRuntime("child stop ended before publishing a result")));
                }
            }
        }
    }
}

fn spawn_late_untrack(shared: Arc<Shared>, id: String, mut rx: StopTicket) {
    tokio::spawn(async move {
        loop {
            if let Some(result) = rx.result() {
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

async fn park_manager_gate(shared: &Shared, phase: SpawnPause) {
    let gate = shared
        .gate
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(gate) = gate.filter(|gate| gate.pause_at == phase) {
        let release = gate.release.notified();
        tokio::pin!(release);
        let _ = release.as_mut().enable();
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        release.await;
    }
}

struct StopReport {
    result: tools::OwnedSubagentResult<()>,
    shared: Arc<Shared>,
    diagnostics: Vec<(String, Vec<Arc<StopDiagnostic>>)>,
    _storage: Option<protocol::ContentReservation>,
}
impl StopReport {
    fn into_result(self) -> tools::OwnedSubagentResult<()> {
        for (id, diagnostics) in &self.diagnostics {
            for error in diagnostics {
                error.acknowledged.store(true, Ordering::SeqCst);
            }
            let sender = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .runtimes
                .get(id)
                .and_then(|runtime| runtime.stop_tx.clone());
            if let Some(sender) = sender {
                prune_acknowledged_stop_sources(&sender);
            }
            let stopped = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .runtimes
                .get(id)
                .is_some_and(Resident::physically_stopped);
            if stopped {
                untrack(&self.shared, id);
            }
        }
        self.result
    }
}

async fn dispatch_stop(shared: Arc<Shared>, kind: StopKind) -> tools::OwnedSubagentResult<()> {
    let (tx, rx) = tools::diagnostic_channel(shared.parent.events.budget().as_ref(), None)
        .map_err(tools::OwnedSubagentError::Quota)?;
    struct StopWorker(Arc<Shared>);
    impl Drop for StopWorker {
        fn drop(&mut self) {
            self.0.stop_workers.fetch_sub(1, Ordering::SeqCst);
        }
    }
    shared.stop_workers.fetch_add(1, Ordering::SeqCst);
    let owner = StopWorker(shared.clone());
    let worker = shared.clone();
    tokio::spawn(async move {
        let report = stop_batch(worker.clone(), kind).await;
        let _ = tx.send(report);
        park_manager_gate(&worker, SpawnPause::AfterStopReplySent).await;
        drop(worker);
        drop(owner);
    });
    park_manager_gate(&shared, SpawnPause::BeforeStopReplyConsume).await;
    match rx.await {
        Ok(report) => report.into_result(),
        Err(_) => Err(tools::OwnedSubagentError::from_native(
            SubagentError::Cancelled,
        )),
    }
}

async fn stop_batch(shared: Arc<Shared>, kind: StopKind) -> StopReport {
    let owner = claim_stop_admission(&shared, kind);
    bump_generation(&shared);
    if matches!(kind, StopKind::Shutdown) {
        shared.lifetime.cancel();
    }
    let quota_report = |error, storage| StopReport {
        result: Err(tools::OwnedSubagentError::Quota(error)),
        shared: shared.clone(),
        diagnostics: Vec::new(),
        _storage: storage,
    };
    let budget = shared.parent.events.budget();
    // Reserve actual snapshot arrays and ID clones before allocation. Errors
    // remain shared paid sources; no intermediate diagnostic String is built.
    let (prior_errors, ids, mut storage) = {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let count = state.runtimes.len();
        let bytes = std::mem::size_of::<tools::OwnedSubagentError>()
            + count
                * (2 * std::mem::size_of::<tools::OwnedSubagentError>()
                    + std::mem::size_of::<String>()
                    + std::mem::size_of::<(String, StopWait)>())
            + state.runtimes.keys().map(String::len).sum::<usize>();
        let storage = match budget
            .as_ref()
            .map(|budget| budget.try_reserve(0, bytes))
            .transpose()
        {
            Ok(storage) => storage,
            Err(error) => return quota_report(error, None),
        };
        let mut prior = Vec::with_capacity(2 * count + 1);
        let mut ids = Vec::with_capacity(count);
        for (id, runtime) in &state.runtimes {
            if let Some(error) = &runtime.stop_failed {
                prior.push(error.clone());
            }
            ids.push(id.clone());
        }
        (prior, ids, storage)
    };
    park_manager_gate(&shared, SpawnPause::AfterStopRuntimeSnapshot).await;
    let mut tickets = Vec::with_capacity(ids.len());
    for id in ids {
        tickets.push(begin_stop(&shared, id).await);
    }
    let started = Instant::now();
    // The original snapshot array moves into this collector, retaining its fee.
    let mut errors = prior_errors;
    for (id, ticket) in tickets {
        let timeout_context = match &ticket {
            StopWait::Watch(receiver) => receiver
                .borrow()
                ._metadata
                .as_ref()
                .map(|metadata| metadata.context.clone()),
            StopWait::Ready(_) => None,
        };
        let remaining = STOP_BUDGET.saturating_sub(started.elapsed());
        let result = if remaining.is_zero() {
            poll_stop_receipt(&ticket)
        } else {
            tokio::time::timeout(remaining, wait_ticket(ticket))
                .await
                .ok()
        };
        match result {
            Some(Ok(())) => untrack(&shared, &id),
            Some(Err(error)) => {
                if !errors.iter().any(|old| old.same_source(&error)) {
                    errors.push(error);
                }
            }
            None => {
                // Timeout is unconfirmed, never a successful release. Native
                // timeout wording is retained by its explicit compatibility edge.
                errors.push(match timeout_context {
                    Some(context) => tools::OwnedSubagentError::Unconfirmed(context),
                    None => tools::OwnedSubagentError::StaticRuntime(
                        "child stop ended without a receipt",
                    ),
                });
            }
        }
    }
    let live_result = wait_live_drained(&shared, started).await;
    // Late bootstrap owners can publish after the original runtime snapshot.
    // Measure this exact second snapshot before cloning any original node or ID.
    let diagnostics = {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let count = state.runtimes.len();
        let failures = state
            .runtimes
            .values()
            .filter_map(|runtime| runtime.stop_rx.as_ref())
            .map(|receiver| {
                receiver
                    .borrow()
                    .failures()
                    .filter(|error| !error.acknowledged.load(Ordering::SeqCst))
                    .count()
            })
            .sum::<usize>();
        let bytes = count * std::mem::size_of::<(String, Vec<Arc<StopDiagnostic>>)>()
            + state.runtimes.keys().map(String::len).sum::<usize>()
            + failures
                * (std::mem::size_of::<Arc<StopDiagnostic>>()
                    + std::mem::size_of::<tools::OwnedSubagentError>());
        if let Some(budget) = &budget {
            let mut extra = match budget.try_reserve(0, bytes) {
                Ok(extra) => extra,
                Err(error) => return quota_report(error, storage),
            };
            if let Some(storage) = storage.as_mut() {
                storage
                    .merge_owned(&mut extra)
                    .expect("same collector ledger");
            } else {
                storage = Some(extra);
            }
        }
        // Reserve exact capacities: no implicit minimum Vec allocation is used.
        let mut diagnostics = Vec::with_capacity(count);
        for (id, runtime) in &state.runtimes {
            let Some(receiver) = &runtime.stop_rx else {
                continue;
            };
            let receipt = receiver.borrow();
            let count = receipt
                .failures()
                .filter(|error| !error.acknowledged.load(Ordering::SeqCst))
                .count();
            if count == 0 {
                continue;
            }
            let mut pending = Vec::with_capacity(count);
            for error in receipt
                .failures()
                .filter(|error| !error.acknowledged.load(Ordering::SeqCst))
            {
                pending.push(error.clone());
            }
            diagnostics.push((id.clone(), pending));
        }
        // Retain the admitted array across the following actual source clones.
        if errors.capacity() < errors.len() + failures {
            errors.reserve_exact(failures);
        }
        diagnostics
    };
    for (_, failures) in &diagnostics {
        for failure in failures {
            if !errors.iter().any(|old| old.same_source(&failure.error)) {
                errors.push(failure.error.clone());
            }
        }
    }
    if let Err(message) = live_result {
        errors.push(tools::OwnedSubagentError::StaticRuntime(message));
    }
    if !errors.is_empty() {
        return match tools::OwnedSubagentError::aggregate(&errors, budget.as_ref()) {
            Ok(error) => StopReport {
                result: Err(error),
                shared,
                diagnostics,
                _storage: storage,
            },
            // Never acknowledge errors that could not enter the paid result.
            Err(error) => quota_report(error, storage),
        };
    }
    if matches!(kind, StopKind::Close) {
        restore_owned_admission(&shared, owner);
    }
    if matches!(kind, StopKind::Shutdown) {
        sweep_unfinished_records(&shared);
    }
    StopReport {
        result: Ok(()),
        shared,
        diagnostics,
        _storage: storage,
    }
}

fn sweep_unfinished_records(shared: &Shared) {
    let updated = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let live: BTreeSet<String> = state.runtimes.keys().cloned().collect();
        let mut updated = Vec::new();
        for entry in state.records.values_mut() {
            let record = &mut entry.record;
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

fn emit_subagent_terminal(
    shared: &Shared,
    agent_id: &str,
    workspace: Option<&Arc<protocol::ContentWorkspace>>,
    source: Option<&Arc<crate::PresentationSource>>,
) {
    let Some(workspace) = workspace else {
        emit_subagent_updated(shared, agent_id);
        return;
    };
    // The transition lock is held by settlement. Borrow only changed fields,
    // reserve before cloning, then transfer their actual source owner.
    let prepared = {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(record) = state.records.get(agent_id) else {
            return;
        };
        let snapshot = &record.snapshot;
        let bytes = std::mem::size_of::<SessionEvent>()
            + snapshot.agent_id.len()
            + snapshot.submission_id.as_ref().map_or(0, String::len)
            + snapshot.message.as_ref().map_or(0, String::len);
        workspace.take(1, bytes).map(|guard| {
            let patch = tools::SubagentStatusPatch {
                agent_id: snapshot.agent_id.clone(),
                submission_id: snapshot.submission_id.clone(),
                status: snapshot.status,
                resident: snapshot.resident,
                reloadable: snapshot.reloadable,
                message: snapshot.message.clone(),
                result_truncated: snapshot.result_truncated,
                cancellable: !record.history_only
                    && state.runtimes.get(agent_id).is_some_and(|r| {
                        r.handle.is_some()
                            && r.stop_rx.is_none()
                            && r.stop_failed.is_none()
                            && r.view
                                .admission
                                .inspect_running_prompt_id(|id| id.is_some())
                    }),
            };
            (SessionEvent::SubagentStatusChanged { patch }, guard)
        })
    };
    let mut failure = None;
    let result = match prepared {
        Ok((event, guard)) => shared.parent.events.send_prepaid(
            event,
            workspace.clone(),
            guard,
            source.cloned(),
            &mut failure,
        ),
        Err(_) => {
            fail_child_content_budget(shared, agent_id);
            return;
        }
    };
    if matches!(result, Err(error) if error.is_budget()) {
        fail_child_content_budget(shared, agent_id);
    }
}

fn emit_subagent_updated(shared: &Shared, agent_id: &str) {
    let prepared = (|| {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = state.records.get(agent_id) else {
            return Ok(None);
        };
        let resident = state
            .runtimes
            .get(agent_id)
            .filter(|runtime| !runtime.physically_stopped());
        let live_submission = resident.map(|r| {
            r.view
                .live_submission
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        let live_submission = live_submission.as_ref().and_then(|id| id.as_ref());
        // The original snapshot and its replacement submission coexist during
        // clone/overlay. Pay both before constructing this independent source.
        let source = if shared.parent.events.has_processing() {
            let bytes = std::mem::size_of::<SessionEvent>()
                .saturating_add(
                    record
                        .snapshot
                        .projection_bytes(false)
                        .saturating_sub(std::mem::size_of::<SubagentSnapshot>()),
                )
                .saturating_add(live_submission.map_or(0, String::len));
            Some(
                shared
                    .parent
                    .events
                    .budget()
                    .expect("prepared delivery budget")
                    .try_reserve(1, bytes)
                    .map_err(|_| ())?,
            )
        } else {
            None
        };
        let mut snapshot = record.snapshot.clone();
        if let Some(submission) = live_submission {
            snapshot.submission_id = Some(submission.clone());
        }
        if let Some(resident) = resident {
            if let Some(status) = *resident
                .view
                .live_status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                snapshot.status = status;
            }
        }
        Ok(Some((snapshot, source)))
    })();
    let sent = match prepared {
        Ok(Some((snapshot, source))) => shared
            .parent
            .events
            .send_reserved(SessionEvent::SubagentUpdated { snapshot }, source),
        Ok(None) => return,
        Err(()) => {
            fail_child_content_budget(shared, agent_id);
            return;
        }
    };
    if sent.is_err_and(|error| error.is_budget()) {
        fail_child_content_budget(shared, agent_id);
    }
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
    if let Some(budget) = shared.parent.events.budget() {
        let sender = resident.stop_tx.clone();
        if let Some(handle) = resident.handle.as_mut() {
            if let Err(error) = handle.bind_stop_funding(&id, &budget, sender.as_ref()) {
                return (
                    id,
                    StopWait::Ready(Err(tools::OwnedSubagentError::Quota(error))),
                );
            }
        }
    }
    if let Some(handle) = resident.handle.as_mut() {
        handle.bind_native_stop_funding(&id);
    }
    // Only the worker that owns the handle may retry cleanup. An outstanding
    // receipt remains shared; a failed worker restores ownership before it
    // publishes the error, allowing the next request to continue cleanup.
    if let Some(rx) = resident.stop_rx.clone() {
        let published = rx.borrow().result();
        match published {
            Some(Ok(())) => return (id, StopWait::Watch(StopTicket::new(rx))),
            Some(Err(_)) if resident.handle.is_some() => {}
            _ => return (id, StopWait::Watch(StopTicket::new(rx))),
        }
    }
    let storage = match resident
        .handle
        .as_ref()
        .map(|handle| handle.stop_funding().reserve_node())
    {
        Some(Ok(storage)) => storage,
        Some(Err(error)) => {
            return (
                id,
                StopWait::Ready(Err(tools::OwnedSubagentError::Quota(error))),
            )
        }
        None => None,
    };
    let outcome = match resident
        .handle
        .as_ref()
        .map(|handle| handle.stop_funding().prepare_outcome())
    {
        Some(Ok(outcome)) => outcome,
        Some(Err(error)) => {
            return (
                id,
                StopWait::Ready(Err(tools::OwnedSubagentError::Quota(error))),
            )
        }
        None => {
            return (
                id,
                StopWait::Ready(Err(tools::OwnedSubagentError::StaticRuntime(
                    "child stop has no physical handle",
                ))),
            )
        }
    };
    resident.stop_failed = None;
    let Some(handle) = resident.handle.take() else {
        return (
            id.clone(),
            StopWait::Ready(Err(tools::OwnedSubagentError::from_native(
                SubagentError::Runtime(format!("child handle missing for {id}")),
            ))),
        );
    };
    // Leave the event supervisor running so a turn that already finished can
    // still record Completed or Failed. Aborting it here made untrack treat
    // that agent as a crash.
    let events_task = resident.events.take();
    let events_stop = resident.events_stop.clone();
    let (tx, rx) = match (&resident.stop_tx, &resident.stop_rx) {
        (Some(tx), Some(rx)) => (tx.clone(), rx.clone()),
        _ => handle.stop_funding().channel(),
    };
    tx.send_modify(|receipt| {
        receipt.result = None;
        receipt.attempt = Some(outcome.clone());
    });
    resident.stop_tx = Some(tx.clone());
    resident.stop_rx = Some(rx.clone());
    state.stopping.insert(id.clone());
    drop(state);
    drop(_lock);
    let shared_for_task = Arc::clone(shared);
    let id_for_task = id.clone();
    tokio::spawn(async move {
        let result = match handle.shutdown_subagents_owned().await {
            Ok(()) => handle.shutdown().await.map_err(|message| {
                tools::OwnedSubagentError::from_native(SubagentError::Runtime(message))
                    .with_context(handle.stop_funding().context.clone())
            }),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            restore_after_stop_failure(
                &shared_for_task,
                &id_for_task,
                handle,
                events_task,
                error.clone(),
            );
            publish_stop_result(&tx, Err(error), storage);
            return;
        }
        events_stop.cancel();
        if let Some(task) = events_task {
            if let Err(error) = task.await {
                let error = tools::OwnedSubagentError::from_native(SubagentError::Runtime(
                    format!("child event consumer did not complete: {error}"),
                ))
                .with_context(handle.stop_funding().context.clone());
                restore_after_stop_failure(
                    &shared_for_task,
                    &id_for_task,
                    handle,
                    None,
                    error.clone(),
                );
                publish_stop_result(&tx, Err(error), storage);
                return;
            }
        }
        // Dropping SessionHandle is insufficient: external chat clones can
        // retain the real writer lease. Close and join its owner explicitly.
        if let Err(error) = handle.shutdown_history_owned().await {
            let error = match error {
                tools::OwnedSubagentError::Persistence(source) => {
                    tools::OwnedSubagentError::Runtime(source)
                }
                error => error,
            };
            restore_after_stop_failure(&shared_for_task, &id_for_task, handle, None, error.clone());
            publish_stop_result(&tx, Err(error), storage);
            return;
        }
        drop(handle);
        publish_stop_result(&tx, Ok(()), storage);
    });
    // Capture this operation before releasing the outer locks. A fast retry
    // may already have replaced the global latest receipt before we return.
    (
        id,
        StopWait::Watch(StopTicket {
            receipt: rx,
            outcome,
        }),
    )
}

fn restore_after_stop_failure(
    shared: &Shared,
    id: &str,
    handle: SessionHandle,
    events: Option<JoinHandle<()>>,
    error: tools::OwnedSubagentError,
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
        resident.stop_failed = Some(error);
    } else if let Some(task) = events {
        task.abort();
    }
    state.stopping.remove(id);
    // A committed eviction failure retains the original capacity/error
    // contract. Uncommitted cleanup closes admission until its diagnostic is
    // consumed. Explicit close/shutdown already owns its original barrier.
    let uncommitted = state.records.get(id).is_some_and(|record| !record.resident);
    drop(state);
    if uncommitted {
        let mut gate = admission_gate(shared);
        if gate.mode == AdmissionMode::Open {
            gate.owner = gate.owner.wrapping_add(1);
            gate.mode = AdmissionMode::Barrier;
        }
    }
}

#[cfg(test)]
fn original_stop_failure(receipt: &watch::Receiver<StopReceipt>) -> Option<String> {
    receipt
        .borrow()
        .first_error
        .as_ref()
        .map(|error| native_stop_message(error.error.clone()))
}

fn poll_stop_receipt(ticket: &StopWait) -> Option<tools::OwnedSubagentResult<()>> {
    match ticket {
        StopWait::Ready(result) => Some(result.clone()),
        StopWait::Watch(rx) => rx.result(),
    }
}

async fn wait_ticket(ticket: StopWait) -> tools::OwnedSubagentResult<()> {
    match ticket {
        StopWait::Ready(result) => result,
        StopWait::Watch(mut rx) => loop {
            if let Some(result) = rx.result() {
                return result;
            }
            if rx.changed().await.is_err() {
                return Err(tools::OwnedSubagentError::StaticRuntime(
                    "child stop ended before publishing a result",
                ));
            }
        },
    }
}

fn untrack(shared: &Shared, id: &str) {
    let mut retired = None;
    let record = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.stopping.remove(id);
        let Some(mut record) = state.records.get(id).map(|entry| entry.record.clone()) else {
            if state
                .runtimes
                .get(id)
                .is_some_and(Resident::pending_diagnostics)
            {
                return;
            }
            retired = state.runtimes.remove(id);
            drop(state);
            drop(retired);
            return;
        };
        let keep_diagnostics = state
            .runtimes
            .get(id)
            .is_some_and(Resident::pending_diagnostics);
        if !record.resident {
            if !keep_diagnostics {
                retired = state.runtimes.remove(id);
                let discard = retired
                    .as_ref()
                    .is_some_and(|runtime| runtime.discard_record);
                if discard {
                    state.records.remove(id);
                    state.configs.remove(id);
                    state.disk_total = state.disk_total.saturating_sub(1);
                }
                drop(state);
                drop(retired);
                if discard {
                    let _ = shared.store.remove_record(id);
                }
            }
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
        if !keep_diagnostics {
            retired = state.runtimes.remove(id);
        }
        state.records.insert(id.to_string(), record.clone().into());
        record
    };
    drop(retired);
    let _ = shared.store.write_record(&record);
    emit_subagent_updated(shared, id);
}

struct ForkAdmission {
    shared: Arc<Shared>,
    owner: u64,
}
impl Drop for ForkAdmission {
    fn drop(&mut self) {
        restore_owned_admission(&self.shared, self.owner);
    }
}

struct ForkRecord {
    record: SubagentRecord,
    raw: serde_json::Value,
}
fn fork_metadata(
    parent: &Path,
    record: SubagentRecord,
) -> Result<Box<dyn protocol::ForkMetadata>, String> {
    let path = child_history_dir(parent)?.join(format!("{}.meta.json", record.snapshot.agent_id));
    let raw = match chat::SessionTransactions::read_owned_file(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
        Err(chat::ChatError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Null
        }
        Err(error) => return Err(error.to_string()),
    };
    Ok(Box::new(ForkRecord { record, raw }))
}
impl protocol::ForkMetadata for ForkRecord {
    fn submission_id(&self) -> Option<&str> {
        self.record.snapshot.submission_id.as_deref()
    }
    fn remap(
        &self,
        agent: &str,
        parent: &str,
        path: Option<&Path>,
        turns: &BTreeMap<String, String>,
    ) -> serde_json::Value {
        fn overlay(raw: &mut serde_json::Value, known: serde_json::Value) {
            match (raw, known) {
                (serde_json::Value::Object(raw), serde_json::Value::Object(known)) => {
                    for (key, value) in known {
                        overlay(raw.entry(key).or_insert(serde_json::Value::Null), value);
                    }
                }
                (raw, known) => *raw = known,
            }
        }
        let mut raw = self.raw.clone();
        overlay(
            &mut raw,
            protocol::ForkMetadata::remap(&self.record, agent, parent, path, turns),
        );
        raw
    }
}
impl protocol::ForkMetadata for SubagentRecord {
    fn submission_id(&self) -> Option<&str> {
        self.snapshot.submission_id.as_deref()
    }
    fn remap(
        &self,
        agent: &str,
        parent_native: &str,
        path: Option<&Path>,
        turns: &BTreeMap<String, String>,
    ) -> serde_json::Value {
        let mut record = self.clone();
        record.history_only = true;
        if let Some(id) = &mut record.snapshot.submission_id {
            if let Some(mapped) = turns.get(id) {
                *id = mapped.clone();
            }
        }
        record.parent_session_id = parent_native.into();
        record.snapshot.agent_id = agent.into();
        record.snapshot.session_path = path.map(|path| path.to_string_lossy().into_owned());
        record.resident = false;
        record.reloadable = false;
        record.snapshot.resident = false;
        record.snapshot.reloadable = false;
        record.snapshot.follow_up = None;
        record.snapshot.activity_name = None;
        record.snapshot.activity_summary = None;
        if matches!(
            record.snapshot.status,
            SubagentStatus::Pending | SubagentStatus::Running
        ) {
            record.snapshot.status = SubagentStatus::Interrupted;
        }
        serde_json::to_value(record).expect("serializable child history")
    }
}
fn child_history_dir(path: &Path) -> Result<PathBuf, String> {
    Ok(path
        .parent()
        .ok_or_else(|| "missing history parent".to_string())?
        .join("subagents")
        .join(
            path.file_stem()
                .ok_or_else(|| "missing native id".to_string())?,
        ))
}
fn read_fork_records(
    path: &Path,
    budget: &Option<Arc<protocol::ContentBudget>>,
    selected_id: Option<&str>,
) -> Result<
    (
        BTreeMap<String, SubagentRecord>,
        Vec<protocol::ContentReservation>,
    ),
    String,
> {
    let dir = child_history_dir(path)?;
    if std::fs::symlink_metadata(dir.parent().unwrap())
        .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
    {
        return Err("unsafe child container".into());
    }
    let parent = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid parent identity".to_string())?;
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((BTreeMap::new(), Vec::new()))
        }
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        _ => return Err("unsafe child history directory".into()),
    }
    let mut records = BTreeMap::new();
    let mut holds = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name
            .strip_suffix(".meta.json")
            .filter(|id| valid_agent_id(id))
        else {
            continue;
        };
        // Discovery validates every sidecar. Replay rechecks only the selected
        // record, matching the actual directory entry on case-insensitive volumes.
        if selected_id.is_some_and(|selected| selected != id) {
            continue;
        }
        let (bytes, guard) =
            chat::SessionTransactions::read_owned_file_reserved(&entry.path(), budget.as_ref())
                .map_err(|e| e.to_string())?;
        if let Some(guard) = guard {
            holds.push(guard);
        }
        let record: SubagentRecord =
            serde_json::from_slice(&bytes).map_err(|_| "invalid child metadata".to_string())?;
        if record.version != 1
            || record.parent_session_id != parent
            || record.snapshot.agent_id != id
        {
            return Err("child ownership mismatch".into());
        }
        records.insert(id.into(), record);
    }
    Ok((records, holds))
}
fn checked_child_path(parent: &Path, record: &SubagentRecord) -> Result<PathBuf, String> {
    checked_child_snapshot_path(
        parent,
        record
            .snapshot
            .session_path
            .as_deref()
            .ok_or_else(|| "child has no committed history".to_owned())?,
    )
}
fn checked_child_snapshot_path(parent: &Path, path: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(path);
    let directory = child_history_dir(parent)?;
    if path.parent() != Some(directory.as_path())
        || path.extension().is_none_or(|s| s != "jsonl")
        || path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_none_or(|s| uuid::Uuid::parse_str(s).is_err())
    {
        return Err("child history ownership mismatch".into());
    }
    let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("unsafe child history".into());
    }
    Ok(path)
}
pub(crate) fn freeze_disk_tree(
    path: &Path,
    budget: Option<Arc<protocol::ContentBudget>>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<protocol::ForkTree, String>> + Send + '_>,
> {
    Box::pin(async move {
        let (records, metadata_holds) = read_fork_records(path, &budget, None)?;
        let mut tree = protocol::ForkTree::default();
        tree.holds.push(Box::new(metadata_holds));
        for (id, record) in records {
            if record.snapshot.session_path.is_none() {
                tree.interrupted.push(protocol::ForkInterrupted {
                    agent_id: id,
                    parent_native_id: record.parent_session_id.clone(),
                    metadata: fork_metadata(path, record)?,
                });
                continue;
            }
            let child = checked_child_path(path, &record)?;
            let history = chat::SessionTransactions::freeze_disk_history(&child, budget.clone())
                .map_err(|e| e.to_string())?;
            let descendants = freeze_disk_tree(&child, budget.clone()).await?;
            tree.children.push(protocol::ForkChild {
                agent_id: id,
                parent_native_id: record.parent_session_id.clone(),
                history,
                descendants,
                metadata: fork_metadata(path, record)?,
            });
        }
        Ok(tree)
    })
}
