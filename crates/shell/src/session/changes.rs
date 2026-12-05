use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{mpsc, watch, Notify};
use tools::{
    text_line_delta, ChangesAvailability, FileChangeObserver, FileChangeStatus, FileChangeToken,
    SessionChangesSnapshot, ShellChangeObservation, ToolContext, TurnDiffSnapshot,
};

mod shell_diff;
mod turn_diff;
use shell_diff::ShellDiffFence;
pub(super) use turn_diff::TurnDiffGuard;
use turn_diff::{ObservedChange, TurnDiff, TurnDiffHistory, TurnDiffReport, TurnDiffTracker};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ChangesError {
    #[error("unsupported changes ledger schema")]
    Schema,
    #[error("changes ledger session does not match")]
    Identity,
    #[error("changes ledger workspace does not match")]
    Workspace,
    #[error("changes ledger path is invalid")]
    Path,
    #[error("changes ledger exceeds the content budget")]
    Budget,
    #[error("changes ledger is unreadable")]
    Invalid,
}

const SESSION_SCHEMA: u32 = 1;
const TURN_REPORT_SCHEMA: u32 = 2;
const VERSION_BUDGET: usize = 1024 * 1024;
const LEDGER_BUDGET: usize = 16 * 1024 * 1024;

/// In-memory record for one parent session. The sidecar is a separate file so a failed save can leave the previous bytes in place.
pub struct ChangesLedger {
    parent_session_id: String,
    cwd_lex: PathBuf,
    cwd_canon: PathBuf,
    inner: Mutex<Inner>,
    turn_diff: TurnDiffTracker,
    shell_scans: ShellDiffFence,
    work: Arc<Notify>,
    saves: Arc<SaveGate>,
    #[cfg(test)]
    hold_diffs: AtomicBool,
    /// Test gate: park after an empty pop while `Notified` is already held.
    #[cfg(test)]
    empty_gap_hold: AtomicBool,
    #[cfg(test)]
    empty_gap_seen: AtomicBool,
    #[cfg(test)]
    empty_gap_entered: Notify,
    #[cfg(test)]
    empty_gap_release: Notify,
}

struct SaveGate {
    inflight: AtomicUsize,
    done: Notify,
}

#[derive(Default)]
struct Inner {
    scope: ChangesScope,
    revision: u64,
    text_bytes: usize,
    files: BTreeMap<String, FileRec>,
    pending: HashMap<u64, Pending>,
    inflight_ops: HashSet<OpKey>,
    completed: HashSet<OpKey>,
    jobs: VecDeque<DiffJob>,
    inflight: usize,
    /// Popped diffs that have not reached the save gate yet.
    unscheduled_diffs: usize,
    persist_closed: bool,
    display: Vec<mpsc::UnboundedSender<SessionChangesSnapshot>>,
    store: Option<StoreState>,
    turn_history: TurnDiffHistory,
}

struct StoreState {
    session_path: PathBuf,
    save_failed: bool,
    durable_ok: bool,
    /// Failed persists. A success clears only the ids that operation covers.
    failed: HashSet<PersistId>,
}

struct FileRec {
    baseline: Body,
    latest: Body,
    broken: bool,
    additions: Option<usize>,
    deletions: Option<usize>,
    version: u64,
    visible: bool,
    precise: bool,
    diff_ready: bool,
}

struct Pending {
    origin: Option<OpKey>,
    path: String,
    absolute: PathBuf,
    before: RawSnap,
    turn: Option<Arc<TurnDiff>>,
    cancel: Option<tokio_util::sync::CancellationToken>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct OpKey {
    executor: String,
    turn: String,
    call: String,
    path: String,
}

struct DiffJob {
    path: String,
    version: u64,
    before: String,
    after: String,
}

#[derive(Clone)]
enum RawSnap {
    Absent,
    Bytes(Vec<u8>),
    Digest { len: u64, sha256: [u8; 32] },
    Unreadable,
}

#[derive(Clone)]
pub enum RewindRestore {
    Confirmed {
        path: PathBuf,
        bytes: Option<Vec<u8>>,
    },
    Unconfirmed {
        path: PathBuf,
    },
}

enum RewindOp {
    Confirmed {
        path: String,
        bytes: Option<Vec<u8>>,
    },
    Unconfirmed {
        path: String,
    },
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum PersistId {
    EnsureEmpty,
    Pending(OpKey),
    Confirm(OpKey),
    Diff { path: String, version: u64 },
    Rewind(Vec<(String, u8)>),
    TurnDiff { generation: u64, revision: u64 },
    ClearTurns(u64),
}

enum PersistOp {
    EnsureEmpty,
    Pending {
        path: String,
        executor: Option<String>,
        turn: Option<String>,
        call: Option<String>,
        before: RawSnap,
    },
    Confirm {
        path: String,
        executor: Option<String>,
        turn: Option<String>,
        call: Option<String>,
        before: RawSnap,
        after: RawSnap,
        write_ok: bool,
    },
    Diff {
        path: String,
        version: u64,
        added: usize,
        removed: usize,
    },
    Rewind(Vec<RewindOp>),
    TurnDiff(TurnDiffReport),
    ClearTurns(u64),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ChangesScope {
    #[default]
    Session,
    TurnReports,
    Unavailable,
}

impl ChangesScope {
    fn permits(self, op: &PersistOp) -> bool {
        match self {
            Self::Session => true,
            Self::TurnReports => matches!(op, PersistOp::TurnDiff(_) | PersistOp::ClearTurns(_)),
            Self::Unavailable => false,
        }
    }
}

#[derive(Clone)]
enum Body {
    Absent,
    Text(String),
    Digest { len: u64, sha256: String },
    Unreadable,
}

#[derive(Serialize, Deserialize)]
struct EncodedLedger {
    schema: u32,
    parent_session_id: String,
    cwd: String,
    revision: u64,
    files: Vec<EncodedFile>,
    pending: Vec<EncodedPending>,
    completed: Vec<EncodedOp>,
    #[serde(default, skip_serializing_if = "TurnDiffHistory::is_empty")]
    turn_history: TurnDiffHistory,
}

#[derive(Serialize, Deserialize)]
struct EncodedFile {
    path: String,
    baseline: EncodedBody,
    latest: EncodedBody,
    continuity: String,
    additions: Option<usize>,
    deletions: Option<usize>,
    version: u64,
    visible: bool,
    precise: bool,
    diff_ready: bool,
}

#[derive(Serialize, Deserialize)]
struct EncodedPending {
    token: u64,
    path: String,
    executor_session_id: Option<String>,
    turn_id: Option<String>,
    call_id: Option<String>,
    before: EncodedBody,
}

#[derive(Serialize, Deserialize)]
struct EncodedOp {
    executor_session_id: String,
    turn_id: String,
    call_id: String,
    path: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind")]
enum EncodedBody {
    Absent,
    Text {
        text: String,
    },
    Digest {
        exists: bool,
        len: u64,
        sha256: String,
    },
    Unreadable,
}

impl ChangesLedger {
    pub fn new(parent_session_id: String, cwd: PathBuf) -> Arc<Self> {
        Self::boot(parent_session_id, cwd, Inner::default())
    }

    pub fn snapshot(&self) -> SessionChangesSnapshot {
        self.lock().view(&self.parent_session_id)
    }

    pub(super) fn begin_turn_diff(
        self: &Arc<Self>,
        executor_session_id: &str,
        turn_id: &str,
    ) -> Option<TurnDiffGuard> {
        if executor_session_id != self.parent_session_id {
            return None;
        }
        let (guard, report) = self.turn_diff.start(turn_id);
        if self.lock().turn_history.insert(report.clone()) {
            let op = PersistOp::TurnDiff(report);
            if let Some(target) = self.begin_save(&op) {
                let ledger = Arc::clone(self);
                tokio::spawn(async move { ledger.save_reserved(target, op).await });
            }
        }
        Some(guard)
    }

    pub(super) fn subscribe_turn_diff(&self) -> watch::Receiver<TurnDiffSnapshot> {
        self.turn_diff.subscribe()
    }

    pub(super) async fn clear_turn_diff(&self, executor_session_id: &str) {
        if executor_session_id != self.parent_session_id {
            return;
        }
        if let Some(generation) = self.turn_diff.clear() {
            self.lock().turn_history.clear(generation);
            self.save_now(PersistOp::ClearTurns(generation)).await;
        }
    }

    async fn record_turn_changes(
        &self,
        turn: Arc<TurnDiff>,
        changes: Vec<ObservedChange>,
        complete: bool,
    ) {
        if changes.is_empty() && complete {
            return;
        }
        match tokio::task::spawn_blocking(move || turn.apply(changes, complete)).await {
            Ok(report) => self.save_turn_diff(report).await,
            Err(error) => tracing::warn!(%error, "turn diff calculation failed"),
        }
    }

    async fn save_turn_diff(&self, report: TurnDiffReport) {
        let retained = self.lock().turn_history.insert(report.clone());
        self.turn_diff.publish(&report);
        if retained {
            self.save_now(PersistOp::TurnDiff(report)).await;
        }
    }

    /// Baseline and latest text captured from the file backend, when both are text.
    pub fn file_text(&self, path: &str) -> Option<(String, String)> {
        let inner = self.lock();
        let file = inner.files.get(path)?;
        match (&file.baseline, &file.latest) {
            (Body::Text(before), Body::Text(after)) => Some((before.clone(), after.clone())),
            _ => None,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, ChangesError> {
        let encoded = self.lock().encode(&self.parent_session_id, &self.cwd_canon);
        serde_json::to_vec(&encoded).map_err(|_| ChangesError::Invalid)
    }

    pub fn restore(
        parent_session_id: &str,
        cwd: &Path,
        bytes: &[u8],
    ) -> Result<Arc<Self>, ChangesError> {
        let cwd_canon = canonical_cwd(cwd);
        let mut inner = decode_bytes(bytes, parent_session_id, &cwd_canon)?;
        collapse_pending(&mut inner);
        let ledger = Self::boot(parent_session_id.to_string(), cwd.to_path_buf(), inner);
        ledger.work.notify_one();
        Ok(ledger)
    }

    pub async fn open_new(
        parent_session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
    ) -> Arc<Self> {
        tokio::task::spawn_blocking(move || {
            Self::open_stored(false, parent_session_id, cwd, session_path)
        })
        .await
        .expect("changes ledger open")
    }

    pub async fn open_resume(
        parent_session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
    ) -> Arc<Self> {
        tokio::task::spawn_blocking(move || {
            Self::open_stored(true, parent_session_id, cwd, session_path)
        })
        .await
        .expect("changes ledger open")
    }

    pub async fn initialize_empty_store(
        parent_session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
    ) -> Result<(), String> {
        tokio::task::spawn_blocking(move || {
            let cwd_canon = canonical_cwd(&cwd);
            commit_op(
                &session_path,
                &parent_session_id,
                &cwd_canon,
                ChangesScope::Session,
                PersistOp::EnsureEmpty,
            )
            .map(|_| ())
            .map_err(|err| format!("failed to initialize changes ledger: {err}"))
        })
        .await
        .map_err(|err| format!("changes ledger init task failed: {err}"))?
    }

    pub(crate) fn open_stored(
        resume: bool,
        parent_session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
    ) -> Arc<Self> {
        if !resume {
            let inner = Inner {
                store: Some(StoreState {
                    session_path,
                    save_failed: false,
                    durable_ok: false,
                    failed: HashSet::new(),
                }),
                ..Inner::default()
            };
            let ledger = Self::boot(parent_session_id, cwd, inner);
            ledger.persist_now(PersistOp::EnsureEmpty);
            return ledger;
        }
        let bytes = match chat::read_changes_bytes(&session_path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                // The aggregate baseline cannot be recovered, but new turns can
                // create a reports-only sidecar when their first report is saved.
                return Self::open_without_session_changes(
                    parent_session_id,
                    cwd,
                    session_path,
                    ChangesScope::TurnReports,
                );
            }
            Err(_) => {
                return Self::open_without_session_changes(
                    parent_session_id,
                    cwd,
                    session_path,
                    ChangesScope::Unavailable,
                );
            }
        };
        match Self::restore(&parent_session_id, &cwd, &bytes) {
            Ok(ledger) => {
                ledger.lock().store = Some(StoreState {
                    session_path,
                    save_failed: false,
                    durable_ok: true,
                    failed: HashSet::new(),
                });
                ledger
            }
            Err(_) => Self::open_without_session_changes(
                parent_session_id,
                cwd,
                session_path,
                ChangesScope::Unavailable,
            ),
        }
    }

    fn open_without_session_changes(
        parent_session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
        scope: ChangesScope,
    ) -> Arc<Self> {
        let inner = Inner {
            scope,
            store: Some(StoreState {
                session_path,
                save_failed: false,
                durable_ok: false,
                failed: HashSet::new(),
            }),
            ..Inner::default()
        };
        Self::boot(parent_session_id, cwd, inner)
    }

    pub async fn wait_saves(&self) {
        loop {
            let notified = self.saves.done.notified();
            if self.saves.inflight.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn stores_session(&self, session_path: &Path) -> bool {
        self.lock()
            .store
            .as_ref()
            .is_some_and(|store| store.session_path == session_path)
    }

    /// Refuse new saves, wait for in-flight saves and diffs already computing,
    /// and return before the sidecar is removed.
    pub(crate) async fn quiesce_for_delete(&self) {
        self.close_persists();
        loop {
            let saves_done = self.saves.done.notified();
            let work_done = self.work.notified();
            if self.delete_idle() {
                return;
            }
            tokio::select! {
                _ = saves_done => {}
                _ = work_done => {}
            }
        }
    }

    pub async fn apply_rewind(&self, updates: &[RewindRestore]) {
        if updates.is_empty() || self.is_unavailable() {
            return;
        }
        let mut ops = Vec::new();
        for update in updates {
            let (path, confirmed) = match update {
                RewindRestore::Confirmed { path, bytes } => (path, Some(bytes.clone())),
                RewindRestore::Unconfirmed { path } => (path, None),
            };
            let Some(rel) = relative_path(&self.cwd_lex, &self.cwd_canon, path) else {
                continue;
            };
            if !self.lock().files.contains_key(&rel) {
                continue;
            }
            ops.push(match confirmed {
                Some(bytes) => RewindOp::Confirmed { path: rel, bytes },
                None => RewindOp::Unconfirmed { path: rel },
            });
        }
        if ops.is_empty() {
            return;
        }
        let jobs = {
            let mut inner = self.lock();
            let jobs = apply_rewind_ops(&mut inner, &ops);
            publish(&mut inner, &self.parent_session_id);
            jobs
        };
        for job in jobs {
            self.enqueue(job);
        }
        self.save_now(PersistOp::Rewind(ops)).await;
    }

    #[cfg(test)]
    pub(crate) fn hold_diffs_for_test(&self, hold: bool) {
        self.hold_diffs.store(hold, Ordering::SeqCst);
        if !hold {
            self.work.notify_waiters();
        }
    }

    #[cfg(test)]
    fn is_diffs_held(&self) -> bool {
        self.hold_diffs.load(Ordering::SeqCst)
    }

    #[cfg(not(test))]
    #[inline(always)]
    fn is_diffs_held(&self) -> bool {
        false
    }

    /// Park the diff worker after it has created `Notified` and observed an
    /// empty queue, before that future is awaited.
    #[cfg(test)]
    fn arm_empty_queue_gap(&self) {
        self.empty_gap_seen.store(false, Ordering::SeqCst);
        self.empty_gap_hold.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    async fn wait_empty_queue_gap(&self) {
        loop {
            let entered = self.empty_gap_entered.notified();
            if self.empty_gap_seen.load(Ordering::SeqCst) {
                return;
            }
            entered.await;
        }
    }

    #[cfg(test)]
    fn release_empty_queue_gap(&self) {
        self.empty_gap_hold.store(false, Ordering::SeqCst);
        self.empty_gap_release.notify_waiters();
    }

    #[cfg(test)]
    async fn pause_after_empty_queue(&self) {
        if !self.empty_gap_hold.load(Ordering::SeqCst) {
            return;
        }
        self.empty_gap_seen.store(true, Ordering::SeqCst);
        self.empty_gap_entered.notify_waiters();
        loop {
            let release = self.empty_gap_release.notified();
            if !self.empty_gap_hold.load(Ordering::SeqCst) {
                return;
            }
            release.await;
        }
    }

    #[cfg(test)]
    fn diff_computing(&self) -> bool {
        self.lock().inflight > 0
    }

    /// Popped diffs have reached the save gate, and every save has finished.
    #[cfg(test)]
    fn persist_idle(&self) -> bool {
        let inner = self.lock();
        inner.inflight == 0
            && inner.unscheduled_diffs == 0
            && inner.jobs.is_empty()
            && self.saves.inflight.load(Ordering::SeqCst) == 0
    }

    #[cfg(test)]
    fn persists_closed(&self) -> bool {
        self.lock().persist_closed
    }

    pub fn subscribe_display(&self) -> mpsc::UnboundedReceiver<SessionChangesSnapshot> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.lock().display.push(tx);
        rx
    }

    fn boot(parent_session_id: String, cwd: PathBuf, inner: Inner) -> Arc<Self> {
        let turn_diff = TurnDiffTracker::new(&parent_session_id, &inner.turn_history);
        let ledger = Arc::new(Self {
            parent_session_id,
            cwd_lex: lexical(&cwd),
            cwd_canon: canonical_cwd(&cwd),
            inner: Mutex::new(inner),
            turn_diff,
            shell_scans: ShellDiffFence::default(),
            work: Arc::new(Notify::new()),
            saves: Arc::new(SaveGate {
                inflight: AtomicUsize::new(0),
                done: Notify::new(),
            }),
            #[cfg(test)]
            hold_diffs: AtomicBool::new(false),
            #[cfg(test)]
            empty_gap_hold: AtomicBool::new(false),
            #[cfg(test)]
            empty_gap_seen: AtomicBool::new(false),
            #[cfg(test)]
            empty_gap_entered: Notify::new(),
            #[cfg(test)]
            empty_gap_release: Notify::new(),
        });
        spawn_worker(&ledger);
        ledger
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn has_pending_diff(&self) -> bool {
        let inner = self.lock();
        inner.inflight > 0 || !inner.jobs.is_empty()
    }

    #[cfg(test)]
    fn version_of(&self, path: &str) -> Option<u64> {
        self.lock().files.get(path).map(|file| file.version)
    }

    #[cfg(test)]
    fn finish_diff(&self, path: &str, version: u64, added: usize, removed: usize) {
        let mut inner = self.lock();
        if !apply_diff(&mut inner, path, version, added, removed) {
            return;
        }
        inner.revision = inner.revision.saturating_add(1);
        publish(&mut inner, &self.parent_session_id);
    }

    fn enqueue(&self, job: DiffJob) {
        self.lock().jobs.push_back(job);
        self.work.notify_waiters();
    }

    fn close_persists(&self) {
        {
            let mut inner = self.lock();
            inner.persist_closed = true;
            inner.jobs.clear();
        }
        self.work.notify_waiters();
    }

    fn delete_idle(&self) -> bool {
        let inner = self.lock();
        inner.persist_closed
            && inner.unscheduled_diffs == 0
            && self.saves.inflight.load(Ordering::SeqCst) == 0
    }

    fn is_persist_closed(&self) -> bool {
        self.lock().persist_closed
    }

    /// Pop one diff, or drop queued work once persists are closed.
    /// The popped job stays in `unscheduled_diffs` until the save gate.
    fn take_diff_job(&self) -> Option<DiffJob> {
        let mut inner = self.lock();
        if inner.persist_closed {
            inner.jobs.clear();
            return None;
        }
        let job = inner.jobs.pop_front()?;
        inner.inflight += 1;
        inner.unscheduled_diffs += 1;
        Some(job)
    }

    fn abandon_held_diff(&self) {
        {
            let mut inner = self.lock();
            inner.inflight = inner.inflight.saturating_sub(1);
            inner.unscheduled_diffs = inner.unscheduled_diffs.saturating_sub(1);
        }
        self.work.notify_waiters();
    }

    fn begin_save(&self, op: &PersistOp) -> Option<(PathBuf, ChangesScope)> {
        let inner = self.lock();
        if inner.persist_closed || !inner.scope.permits(op) {
            return None;
        }
        let store = inner.store.as_ref()?;
        let path = store.session_path.clone();
        self.saves.inflight.fetch_add(1, Ordering::SeqCst);
        Some((path, inner.scope))
    }

    fn complete_job(&self, path: &str, version: u64, added: usize, removed: usize) {
        let mut inner = self.lock();
        if apply_diff(&mut inner, path, version, added, removed) {
            inner.revision = inner.revision.saturating_add(1);
            publish(&mut inner, &self.parent_session_id);
        }
        inner.inflight = inner.inflight.saturating_sub(1);
    }

    fn is_unavailable(&self) -> bool {
        self.lock().scope != ChangesScope::Session
    }

    fn note_inflight(&self, delta: isize) {
        if delta > 0 {
            self.saves
                .inflight
                .fetch_add(delta as usize, Ordering::SeqCst);
            return;
        }
        let previous = self
            .saves
            .inflight
            .fetch_sub((-delta) as usize, Ordering::SeqCst);
        if previous == 1 {
            self.saves.done.notify_waiters();
        }
    }

    fn persist_now(&self, op: PersistOp) {
        let id = persist_id(&op);
        let Some((path, scope)) = self.begin_save(&op) else {
            return;
        };
        let result = commit_op(&path, &self.parent_session_id, &self.cwd_canon, scope, op);
        self.finish_save(id, Ok(result));
    }

    async fn save_now(&self, op: PersistOp) {
        let Some(target) = self.begin_save(&op) else {
            return;
        };
        self.save_reserved(target, op).await;
    }

    async fn save_reserved(&self, (path, scope): (PathBuf, ChangesScope), op: PersistOp) {
        let id = persist_id(&op);
        let parent_id = self.parent_session_id.clone();
        let cwd = self.cwd_canon.clone();
        let result =
            tokio::task::spawn_blocking(move || commit_op(&path, &parent_id, &cwd, scope, op))
                .await;
        self.finish_save(id, result);
    }

    fn schedule_diff_save(self: &Arc<Self>, op: PersistOp) {
        let target = {
            let mut inner = self.lock();
            inner.unscheduled_diffs = inner.unscheduled_diffs.saturating_sub(1);
            if inner.persist_closed || !inner.scope.permits(&op) {
                None
            } else {
                inner.store.as_ref().map(|store| {
                    self.saves.inflight.fetch_add(1, Ordering::SeqCst);
                    (store.session_path.clone(), inner.scope)
                })
            }
        };
        self.work.notify_waiters();
        let Some(target) = target else {
            return;
        };
        let ledger = Arc::clone(self);
        tokio::spawn(async move { ledger.save_reserved(target, op).await });
    }

    fn finish_save(
        &self,
        id: PersistId,
        result: Result<std::io::Result<bool>, tokio::task::JoinError>,
    ) {
        let applied = match result {
            Ok(Ok(applied)) => Some(applied),
            Ok(Err(_)) | Err(_) => None,
        };
        {
            let mut inner = self.lock();
            let open = inner.store.is_some() && inner.scope != ChangesScope::Unavailable;
            if open {
                let superseded = save_failure_already_superseded(&id, &inner);
                if applied == Some(true) {
                    let versions = versions_for_clear(&id, &inner.files);
                    if let Some(store) = inner.store.as_mut() {
                        clear_saved_failure(store, &id, &versions);
                    }
                } else if applied.is_none() && !superseded {
                    if let Some(store) = inner.store.as_mut() {
                        store.failed.insert(id);
                        store.save_failed = true;
                    }
                }
            }
            publish(&mut inner, &self.parent_session_id);
        }
        self.note_inflight(-1);
    }
}

/// A failed diff is already stale when this file's version moved on before
/// the replace finished. The newer commit's clear has run, and no later save
/// of this path is guaranteed to drop the id. An equal version is still the
/// outstanding stats save.
fn save_failure_already_superseded(id: &PersistId, inner: &Inner) -> bool {
    match id {
        PersistId::Diff { path, version } => inner
            .files
            .get(path)
            .is_some_and(|file| file.version > *version),
        PersistId::TurnDiff {
            generation,
            revision,
        } => inner.turn_history.supersedes(*generation, *revision),
        _ => false,
    }
}

/// A confirm covers that write's pending id too. A diff covers older failed
/// diffs of the same path. A confirm or rewind also drops a failed diff whose
/// version is behind that file's current version. An equal version is still
/// the outstanding stats save: the new diff may not be scheduled yet.
/// Callers must not use this when `apply_diff` declined.
fn clear_saved_failure(store: &mut StoreState, id: &PersistId, versions: &[(String, u64)]) {
    // Every successful store transaction has established a valid sidecar.
    // It supersedes empty-store initialization, but not unrelated failed writes.
    store.failed.remove(&PersistId::EnsureEmpty);
    match id {
        PersistId::Confirm(key) => {
            store.failed.remove(&PersistId::Pending(key.clone()));
            store.failed.remove(&PersistId::Confirm(key.clone()));
        }
        PersistId::Diff { path, version } => {
            store.failed.retain(|failed| match failed {
                PersistId::Diff {
                    path: failed_path,
                    version: failed_version,
                } => failed_path != path || *failed_version > *version,
                _ => true,
            });
        }
        PersistId::TurnDiff {
            generation,
            revision,
        } => {
            store.failed.retain(|failed| !matches!(failed, PersistId::TurnDiff { generation: old, revision: version } if old == generation && version <= revision));
        }
        PersistId::ClearTurns(generation) => {
            store.failed.retain(|failed| !matches!(failed, PersistId::TurnDiff { generation: old, .. } | PersistId::ClearTurns(old) if old <= generation));
        }
        other => {
            store.failed.remove(other);
        }
    }
    if !versions.is_empty() {
        store.failed.retain(|failed| match failed {
            PersistId::Diff {
                path,
                version: failed_version,
            } => !versions
                .iter()
                .any(|(cleared, version)| path == cleared && *failed_version < *version),
            _ => true,
        });
    }
    store.save_failed = !store.failed.is_empty();
    if !store.save_failed {
        store.durable_ok = true;
    }
}

/// File versions a successful confirm or rewind may supersede. Captured after
/// the in-memory bump, before this save's diff is required to exist.
fn versions_for_clear(id: &PersistId, files: &BTreeMap<String, FileRec>) -> Vec<(String, u64)> {
    let mut paths = Vec::new();
    match id {
        PersistId::Confirm(key) => paths.push(key.path.as_str()),
        PersistId::Rewind(ops) => {
            for (path, _) in ops {
                paths.push(path.as_str());
            }
        }
        _ => {}
    }
    let mut versions = Vec::new();
    for path in paths {
        if let Some(file) = files.get(path) {
            versions.push((path.to_string(), file.version));
        }
    }
    versions
}

#[async_trait]
impl FileChangeObserver for ChangesLedger {
    async fn before_shell(
        self: Arc<Self>,
        ctx: &ToolContext,
        cwd: &Path,
        writes: Option<tools::ShellWritePlan>,
    ) -> Option<Box<dyn ShellChangeObservation>> {
        shell_diff::capture(self, ctx, cwd, writes).await
    }

    async fn before_write(&self, ctx: &ToolContext, path: &Path) -> Option<FileChangeToken> {
        let turn = self.turn_diff.capture(ctx);
        if turn.is_none() && self.is_unavailable() {
            return None;
        }
        let rel = match tools::FileReadPathMode::for_operation(
            ctx.workspace.as_ref(),
            ctx.files.as_deref(),
        ) {
            tools::FileReadPathMode::Logical => {
                let logical = tools::logical_workspace_path(&ctx.cwd, path);
                parts_under(&logical, &self.cwd_lex)?.join("/")
            }
            tools::FileReadPathMode::Native => relative_path(&self.cwd_lex, &self.cwd_canon, path)?,
        };
        let origin = ctx.change_call.as_ref().map(|call| OpKey {
            executor: call.executor_session_id.clone(),
            turn: call.turn_id.clone(),
            call: call.call_id.clone(),
            path: rel.clone(),
        });
        {
            let inner = self.lock();
            if let Some(origin) = &origin {
                if inner.completed.contains(origin) || inner.inflight_ops.contains(origin) {
                    return None;
                }
            }
        }
        self.shell_scans.note_file_write();
        let before = read_snap(ctx, path).await;
        let prepared = {
            let mut inner = self.lock();
            if let Some(origin) = &origin {
                if inner.completed.contains(origin) || inner.inflight_ops.contains(origin) {
                    return None;
                }
                inner.inflight_ops.insert(origin.clone());
            }
            let token = FileChangeToken::fresh();
            let save_origin = origin.clone();
            inner.pending.insert(
                token.raw(),
                Pending {
                    origin,
                    path: rel.clone(),
                    absolute: path.to_path_buf(),
                    before: before.clone(),
                    turn,
                    cancel: Some(ctx.cancel.clone()),
                },
            );
            (
                token,
                PersistOp::Pending {
                    path: rel,
                    executor: save_origin.as_ref().map(|key| key.executor.clone()),
                    turn: save_origin.as_ref().map(|key| key.turn.clone()),
                    call: save_origin.as_ref().map(|key| key.call.clone()),
                    before,
                },
            )
        };
        let (token, save) = prepared;
        self.save_now(save).await;
        Some(token)
    }

    async fn after_write(&self, ctx: &ToolContext, token: FileChangeToken, write_ok: bool) {
        let pending = self.lock().pending.remove(&token.raw());
        let Some(pending) = pending else {
            return;
        };
        self.shell_scans.note_file_write();
        let after = read_snap(ctx, &pending.absolute).await;
        let changed = should_record(&pending.before, &after, write_ok);
        let save = PersistOp::Confirm {
            path: pending.path.clone(),
            executor: pending.origin.as_ref().map(|key| key.executor.clone()),
            turn: pending.origin.as_ref().map(|key| key.turn.clone()),
            call: pending.origin.as_ref().map(|key| key.call.clone()),
            before: pending.before.clone(),
            after: after.clone(),
            write_ok,
        };
        let job = {
            let mut inner = self.lock();
            if let Some(origin) = pending.origin.clone() {
                inner.inflight_ops.remove(&origin);
                inner.completed.insert(origin);
            }
            if !changed || inner.scope != ChangesScope::Session {
                None
            } else {
                let job = record(&mut inner, &pending.path, &pending.before, &after);
                inner.revision = inner.revision.saturating_add(1);
                publish(&mut inner, &self.parent_session_id);
                job
            }
        };
        self.save_now(save).await;
        if let Some(job) = job {
            self.enqueue(job);
        }
        if changed {
            if let Some(turn) = pending.turn {
                self.record_turn_changes(turn, vec![(pending.path, pending.before, after)], true)
                    .await;
            }
        }
    }
}

impl Drop for ChangesLedger {
    fn drop(&mut self) {
        self.work.notify_waiters();
    }
}

fn spawn_worker(ledger: &Arc<ChangesLedger>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let weak: Weak<ChangesLedger> = Arc::downgrade(ledger);
    tokio::spawn(async move { diff_worker(weak).await });
}

async fn diff_worker(weak: Weak<ChangesLedger>) {
    loop {
        let Some(ledger) = weak.upgrade() else {
            return;
        };
        let work = Arc::clone(&ledger.work);
        // `notify_waiters` stores no permit. This future must exist before the
        // empty check so a job queued in that window still wakes the worker.
        let notified = work.notified();
        if let Some(job) = ledger.take_diff_job() {
            drop(notified);
            let mut ledger = ledger;
            loop {
                if !ledger.is_diffs_held() || ledger.is_persist_closed() {
                    break;
                }
                let work = Arc::clone(&ledger.work);
                let notified = work.notified();
                if !ledger.is_diffs_held() || ledger.is_persist_closed() {
                    break;
                }
                drop(ledger);
                notified.await;
                let Some(next) = weak.upgrade() else {
                    return;
                };
                ledger = next;
            }
            if ledger.is_persist_closed() {
                ledger.abandon_held_diff();
                continue;
            }
            let DiffJob {
                path,
                version,
                before,
                after,
            } = job;
            let (added, removed) =
                tokio::task::spawn_blocking(move || text_line_delta(&before, &after))
                    .await
                    .expect("diff line count");
            let save = PersistOp::Diff {
                path: path.clone(),
                version,
                added,
                removed,
            };
            ledger.complete_job(&path, version, added, removed);
            ledger.schedule_diff_save(save);
            continue;
        }
        #[cfg(test)]
        ledger.pause_after_empty_queue().await;
        drop(ledger);
        notified.await;
    }
}

fn should_record(before: &RawSnap, after: &RawSnap, write_ok: bool) -> bool {
    if matches!(before, RawSnap::Unreadable) || matches!(after, RawSnap::Unreadable) {
        return write_ok;
    }
    !snaps_equal(before, after)
}

fn record(inner: &mut Inner, path: &str, before: &RawSnap, after: &RawSnap) -> Option<DiffJob> {
    let (mut file, zero) = if let Some(mut file) = inner.files.remove(path) {
        let zero = raw_matches(after, &file.baseline);
        if !raw_matches(before, &file.latest) {
            file.broken = true;
        }
        release_body(&mut inner.text_bytes, &file.latest);
        file.latest = store_raw(&mut inner.text_bytes, after);
        file.version = file.version.saturating_add(1);
        (file, zero)
    } else {
        let baseline = store_raw(&mut inner.text_bytes, before);
        let latest = store_raw(&mut inner.text_bytes, after);
        let zero = raw_matches(after, &baseline);
        let broken = matches!(baseline, Body::Unreadable);
        (
            FileRec {
                baseline,
                latest,
                broken,
                additions: None,
                deletions: None,
                version: 1,
                visible: false,
                precise: false,
                diff_ready: false,
            },
            zero,
        )
    };
    let texts = apply_visibility(&mut file, zero);
    let version = file.version;
    inner.jobs.retain(|job| job.path != path);
    inner.files.insert(path.to_owned(), file);
    texts.map(|(before, after_text)| DiffJob {
        path: path.to_owned(),
        version,
        before,
        after: after_text,
    })
}

fn apply_visibility(file: &mut FileRec, zero: bool) -> Option<(String, String)> {
    file.additions = None;
    file.deletions = None;
    file.diff_ready = false;
    if zero {
        file.visible = false;
        file.precise = !file.broken;
        return None;
    }
    file.visible = true;
    if file.broken {
        file.precise = false;
        return None;
    }
    match (diff_text(&file.baseline), diff_text(&file.latest)) {
        (Some(before), Some(after)) => {
            file.precise = true;
            Some((before, after))
        }
        _ => {
            file.precise = false;
            None
        }
    }
}

fn apply_diff(inner: &mut Inner, path: &str, version: u64, added: usize, removed: usize) -> bool {
    let Some(file) = inner.files.get_mut(path) else {
        return false;
    };
    if file.version != version || !file.precise || !file.visible {
        return false;
    }
    file.additions = Some(added);
    file.deletions = Some(removed);
    file.diff_ready = true;
    true
}

fn publish(inner: &mut Inner, parent_session_id: &str) {
    let snap = inner.view(parent_session_id);
    inner.display.retain(|tx| tx.send(snap.clone()).is_ok());
}

fn commit_op(
    session_path: &Path,
    parent_id: &str,
    cwd: &Path,
    scope: ChangesScope,
    op: PersistOp,
) -> std::io::Result<bool> {
    chat::with_changes_lock(session_path, || {
        let existing = chat::read_changes_bytes(session_path)?;
        if matches!(op, PersistOp::EnsureEmpty) && existing.is_some() {
            return Ok(true);
        }
        let mut inner = match existing {
            None => Inner {
                scope,
                ..Inner::default()
            },
            Some(bytes) => decode_bytes(&bytes, parent_id, cwd).map_err(|err| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
            })?,
        };
        if !inner.scope.permits(&op) {
            return Ok(false);
        }
        let applied = apply_persist(&mut inner, op);
        if !applied {
            // A stale operation has no update to save.
            return Ok(false);
        }
        let encoded = inner.encode(parent_id, cwd);
        let bytes = serde_json::to_vec(&encoded).map_err(std::io::Error::other)?;
        chat::write_changes_bytes_atomic(session_path, &bytes)?;
        Ok(applied)
    })
}

fn apply_persist(inner: &mut Inner, op: PersistOp) -> bool {
    match op {
        PersistOp::EnsureEmpty => {}
        PersistOp::Pending {
            path,
            executor,
            turn,
            call,
            before,
        } => {
            let origin = op_key(executor, turn, call, &path);
            let token = FileChangeToken::fresh().raw();
            inner.pending.insert(
                token,
                Pending {
                    origin,
                    path,
                    absolute: PathBuf::new(),
                    before,
                    turn: None,
                    cancel: None,
                },
            );
            inner.revision = inner.revision.saturating_add(1);
        }
        PersistOp::Confirm {
            path,
            executor,
            turn,
            call,
            before,
            after,
            write_ok,
        } => {
            let origin = op_key(executor, turn, call, &path);
            let interrupted = inner
                .pending
                .values()
                .any(|pending| pending.path == path && pending.origin != origin);
            // A later confirmed version supersedes older unconfirmed writes,
            // but cannot prove their continuity or establish a new baseline.
            inner.pending.retain(|_, pending| pending.path != path);
            if let Some(origin) = origin.clone() {
                inner.inflight_ops.remove(&origin);
                inner.completed.insert(origin);
            }
            if should_record(&before, &after, write_ok) || interrupted {
                let before = if interrupted {
                    RawSnap::Unreadable
                } else {
                    before
                };
                let _job = record(inner, &path, &before, &after);
                inner.jobs.clear();
            }
            inner.revision = inner.revision.saturating_add(1);
        }
        PersistOp::Diff {
            path,
            version,
            added,
            removed,
        } => {
            if apply_diff(inner, &path, version, added, removed) {
                inner.revision = inner.revision.saturating_add(1);
                return true;
            }
            return false;
        }
        PersistOp::Rewind(ops) => {
            let _jobs = apply_rewind_ops(inner, &ops);
        }
        PersistOp::TurnDiff(report) => return inner.turn_history.insert(report),
        PersistOp::ClearTurns(generation) => return inner.turn_history.clear(generation),
    }
    true
}

fn apply_rewind_ops(inner: &mut Inner, ops: &[RewindOp]) -> Vec<DiffJob> {
    let mut jobs = Vec::new();
    let mut changed = false;
    for op in ops {
        match op {
            RewindOp::Confirmed { path, bytes } => {
                let Some(file) = inner.files.get_mut(path) else {
                    continue;
                };
                if inner.pending.values().any(|pending| &pending.path == path) {
                    file.broken = true;
                }
                inner.pending.retain(|_, pending| &pending.path != path);
                changed = true;
                if let Some(job) = restore_latest(inner, path, bytes.as_deref()) {
                    jobs.push(job);
                }
            }
            RewindOp::Unconfirmed { path } => {
                if !inner.files.contains_key(path) {
                    continue;
                }
                changed = true;
                {
                    let file = inner
                        .files
                        .get_mut(path)
                        .expect("unconfirmed path was present");
                    mark_unconfirmed(file);
                    file.version = file.version.saturating_add(1);
                }
                inner.jobs.retain(|job| &job.path != path);
            }
        }
    }
    if changed {
        inner.revision = inner.revision.saturating_add(1);
    }
    jobs
}

fn restore_latest(inner: &mut Inner, path: &str, bytes: Option<&[u8]>) -> Option<DiffJob> {
    let after = match bytes {
        None => RawSnap::Absent,
        Some(bytes) => RawSnap::Bytes(bytes.to_vec()),
    };
    let previous = {
        let file = inner
            .files
            .get_mut(path)
            .expect("restored path was present");
        std::mem::replace(&mut file.latest, Body::Absent)
    };
    release_body(&mut inner.text_bytes, &previous);
    let stored = store_raw(&mut inner.text_bytes, &after);
    let (version, texts) = {
        let file = inner
            .files
            .get_mut(path)
            .expect("restored path was present");
        file.latest = stored;
        file.version = file.version.saturating_add(1);
        if matches!(file.baseline, Body::Unreadable) {
            file.broken = true;
        }
        let zero = raw_matches(&after, &file.baseline);
        let version = file.version;
        (version, apply_visibility(file, zero))
    };
    inner.jobs.retain(|job| job.path != path);
    texts.map(|(before, after_text)| DiffJob {
        path: path.to_string(),
        version,
        before,
        after: after_text,
    })
}

fn persist_id(op: &PersistOp) -> PersistId {
    match op {
        PersistOp::EnsureEmpty => PersistId::EnsureEmpty,
        PersistOp::Pending {
            path,
            executor,
            turn,
            call,
            ..
        } => PersistId::Pending(fallback_key(executor, turn, call, path)),
        PersistOp::Confirm {
            path,
            executor,
            turn,
            call,
            ..
        } => PersistId::Confirm(fallback_key(executor, turn, call, path)),
        PersistOp::Diff { path, version, .. } => PersistId::Diff {
            path: path.clone(),
            version: *version,
        },
        PersistOp::Rewind(ops) => PersistId::Rewind(
            ops.iter()
                .map(|op| match op {
                    RewindOp::Confirmed { path, .. } => (path.clone(), 1),
                    RewindOp::Unconfirmed { path } => (path.clone(), 0),
                })
                .collect(),
        ),
        PersistOp::TurnDiff(report) => PersistId::TurnDiff {
            generation: report.generation,
            revision: report.revision,
        },
        PersistOp::ClearTurns(generation) => PersistId::ClearTurns(*generation),
    }
}

fn fallback_key(
    executor: &Option<String>,
    turn: &Option<String>,
    call: &Option<String>,
    path: &str,
) -> OpKey {
    OpKey {
        executor: executor.clone().unwrap_or_default(),
        turn: turn.clone().unwrap_or_default(),
        call: call.clone().unwrap_or_default(),
        path: path.to_string(),
    }
}

fn op_key(
    executor: Option<String>,
    turn: Option<String>,
    call: Option<String>,
    path: &str,
) -> Option<OpKey> {
    match (executor, turn, call) {
        (Some(executor), Some(turn), Some(call)) => Some(OpKey {
            executor,
            turn,
            call,
            path: path.to_string(),
        }),
        _ => None,
    }
}

fn decode_bytes(
    bytes: &[u8],
    parent_session_id: &str,
    cwd_canon: &Path,
) -> Result<Inner, ChangesError> {
    let encoded: EncodedLedger =
        serde_json::from_slice(bytes).map_err(|_| ChangesError::Invalid)?;
    let scope = match encoded.schema {
        SESSION_SCHEMA => ChangesScope::Session,
        TURN_REPORT_SCHEMA => ChangesScope::TurnReports,
        _ => return Err(ChangesError::Schema),
    };
    if encoded.parent_session_id != parent_session_id {
        return Err(ChangesError::Identity);
    }
    if encoded.cwd != path_key(cwd_canon) {
        return Err(ChangesError::Workspace);
    }
    if !encoded.turn_history.validates_paths() {
        return Err(ChangesError::Path);
    }
    if scope == ChangesScope::TurnReports
        && (!encoded.files.is_empty()
            || !encoded.pending.is_empty()
            || !encoded.completed.is_empty())
    {
        return Err(ChangesError::Invalid);
    }
    let mut inner = Inner {
        scope,
        revision: encoded.revision,
        turn_history: encoded.turn_history,
        ..Inner::default()
    };
    for file in encoded.files {
        if !valid_rel(&file.path) || inner.files.contains_key(&file.path) {
            return Err(ChangesError::Path);
        }
        let broken = match file.continuity.as_str() {
            "intact" => false,
            "broken" => true,
            _ => return Err(ChangesError::Invalid),
        };
        let baseline = decode_body(file.baseline, &mut inner.text_bytes)?;
        let latest = decode_body(file.latest, &mut inner.text_bytes)?;
        let precise = file.precise
            && !broken
            && diff_text(&baseline).is_some()
            && diff_text(&latest).is_some();
        let diff_ready =
            precise && file.diff_ready && file.additions.is_some() && file.deletions.is_some();
        if file.visible && precise && !diff_ready {
            if let (Some(before), Some(after)) = (diff_text(&baseline), diff_text(&latest)) {
                inner.jobs.push_back(DiffJob {
                    path: file.path.clone(),
                    version: file.version,
                    before,
                    after,
                });
            }
        }
        inner.files.insert(
            file.path,
            FileRec {
                baseline,
                latest,
                broken,
                additions: if diff_ready { file.additions } else { None },
                deletions: if diff_ready { file.deletions } else { None },
                version: file.version,
                visible: file.visible,
                precise,
                diff_ready,
            },
        );
    }
    for pending in encoded.pending {
        if !valid_rel(&pending.path) {
            return Err(ChangesError::Path);
        }
        let before = raw_from_encoded(pending.before)?;
        let origin = match (
            pending.executor_session_id,
            pending.turn_id,
            pending.call_id,
        ) {
            (Some(executor), Some(turn), Some(call)) => Some(OpKey {
                executor,
                turn,
                call,
                path: pending.path.clone(),
            }),
            (None, None, None) => None,
            _ => return Err(ChangesError::Invalid),
        };
        if let Some(origin) = origin.clone() {
            inner.completed.insert(origin);
        }
        let token = FileChangeToken::fresh().raw();
        inner.pending.insert(
            token,
            Pending {
                origin,
                path: pending.path,
                absolute: PathBuf::new(),
                before,
                turn: None,
                cancel: None,
            },
        );
    }
    for op in encoded.completed {
        if !valid_rel(&op.path) {
            return Err(ChangesError::Path);
        }
        inner.completed.insert(OpKey {
            executor: op.executor_session_id,
            turn: op.turn_id,
            call: op.call_id,
            path: op.path,
        });
    }
    Ok(inner)
}

fn collapse_pending(inner: &mut Inner) {
    let pending: Vec<Pending> = inner.pending.drain().map(|(_, pending)| pending).collect();
    for pending in pending {
        if let Some(origin) = pending.origin {
            inner.completed.insert(origin);
        }
        match inner.files.entry(pending.path) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                mark_unconfirmed(entry.get_mut());
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                // No confirmed baseline or latest version, so the text does not
                // count toward the 16 MiB session budget. The row stays `?`.
                entry.insert(FileRec {
                    baseline: Body::Unreadable,
                    latest: Body::Unreadable,
                    broken: true,
                    additions: None,
                    deletions: None,
                    version: 1,
                    visible: true,
                    precise: false,
                    diff_ready: false,
                });
            }
        }
    }
}

fn raw_from_encoded(body: EncodedBody) -> Result<RawSnap, ChangesError> {
    match decode_body_limited(body)? {
        Body::Absent => Ok(RawSnap::Absent),
        Body::Unreadable => Ok(RawSnap::Unreadable),
        Body::Text(text) => Ok(RawSnap::Bytes(text.into_bytes())),
        Body::Digest { len, sha256 } => {
            let sha256 = parse_sha(&sha256).ok_or(ChangesError::Invalid)?;
            Ok(RawSnap::Digest { len, sha256 })
        }
    }
}

impl Inner {
    fn view(&self, parent_session_id: &str) -> SessionChangesSnapshot {
        let mut files = Vec::new();
        for (path, file) in &self.files {
            if !file.visible {
                continue;
            }
            let (status, additions, deletions) = if !file.precise || !file.diff_ready {
                (FileChangeStatus::Unknown, None, None)
            } else {
                let status = match (&file.baseline, &file.latest) {
                    (Body::Absent, Body::Absent) => FileChangeStatus::Unknown,
                    (Body::Absent, _) => FileChangeStatus::Added,
                    (_, Body::Absent) => FileChangeStatus::Deleted,
                    (Body::Text(_), Body::Text(_)) => FileChangeStatus::Modified,
                    _ => FileChangeStatus::Unknown,
                };
                if status == FileChangeStatus::Unknown {
                    (status, None, None)
                } else {
                    (status, file.additions, file.deletions)
                }
            };
            files.push(tools::FileChangeSnapshot {
                path: path.clone(),
                status,
                additions,
                deletions,
            });
        }
        let (availability, durable) = match (self.scope, &self.store) {
            (ChangesScope::Session, Some(store)) => (
                ChangesAvailability::Ready,
                store.durable_ok && !store.save_failed,
            ),
            (ChangesScope::Session, None) => (ChangesAvailability::Ready, false),
            _ => (ChangesAvailability::Unavailable, false),
        };
        SessionChangesSnapshot {
            parent_session_id: parent_session_id.to_string(),
            revision: self.revision,
            availability,
            durable,
            files,
        }
    }

    fn encode(&self, parent_session_id: &str, cwd_canon: &Path) -> EncodedLedger {
        let files = self
            .files
            .iter()
            .map(|(path, file)| EncodedFile {
                path: path.clone(),
                baseline: encode_body(&file.baseline),
                latest: encode_body(&file.latest),
                continuity: if file.broken {
                    "broken".to_string()
                } else {
                    "intact".to_string()
                },
                additions: file.additions,
                deletions: file.deletions,
                version: file.version,
                visible: file.visible,
                precise: file.precise,
                diff_ready: file.diff_ready,
            })
            .collect();
        let pending = self
            .pending
            .iter()
            .map(|(token, pending)| EncodedPending {
                token: *token,
                path: pending.path.clone(),
                executor_session_id: pending.origin.as_ref().map(|key| key.executor.clone()),
                turn_id: pending.origin.as_ref().map(|key| key.turn.clone()),
                call_id: pending.origin.as_ref().map(|key| key.call.clone()),
                before: encode_raw(&pending.before),
            })
            .collect();
        let completed = self
            .completed
            .iter()
            .map(|key| EncodedOp {
                executor_session_id: key.executor.clone(),
                turn_id: key.turn.clone(),
                call_id: key.call.clone(),
                path: key.path.clone(),
            })
            .collect();
        EncodedLedger {
            schema: if self.scope == ChangesScope::Session {
                SESSION_SCHEMA
            } else {
                TURN_REPORT_SCHEMA
            },
            parent_session_id: parent_session_id.to_string(),
            cwd: path_key(cwd_canon),
            revision: self.revision,
            files,
            pending,
            completed,
            turn_history: self.turn_history.clone(),
        }
    }
}

fn mark_unconfirmed(file: &mut FileRec) {
    file.broken = true;
    file.visible = true;
    file.precise = false;
    file.diff_ready = false;
    file.additions = None;
    file.deletions = None;
}

fn decode_body(body: EncodedBody, text_bytes: &mut usize) -> Result<Body, ChangesError> {
    let decoded = decode_body_limited(body)?;
    account_body(text_bytes, &decoded)?;
    Ok(decoded)
}

fn decode_body_limited(body: EncodedBody) -> Result<Body, ChangesError> {
    match body {
        EncodedBody::Absent => Ok(Body::Absent),
        EncodedBody::Unreadable => Ok(Body::Unreadable),
        EncodedBody::Text { text } => {
            if text.len() > VERSION_BUDGET {
                return Err(ChangesError::Budget);
            }
            Ok(Body::Text(text))
        }
        EncodedBody::Digest { sha256, len, .. } => {
            if parse_sha(&sha256).is_none() {
                return Err(ChangesError::Invalid);
            }
            Ok(Body::Digest { len, sha256 })
        }
    }
}

fn account_body(text_bytes: &mut usize, body: &Body) -> Result<(), ChangesError> {
    if let Body::Text(text) = body {
        if text_bytes.saturating_add(text.len()) > LEDGER_BUDGET {
            return Err(ChangesError::Budget);
        }
        *text_bytes += text.len();
    }
    Ok(())
}

fn encode_body(body: &Body) -> EncodedBody {
    match body {
        Body::Absent => EncodedBody::Absent,
        Body::Unreadable => EncodedBody::Unreadable,
        Body::Text(text) => EncodedBody::Text { text: text.clone() },
        Body::Digest { len, sha256 } => EncodedBody::Digest {
            exists: true,
            len: *len,
            sha256: sha256.clone(),
        },
    }
}

fn encode_raw(raw: &RawSnap) -> EncodedBody {
    encode_body(&store_raw(&mut 0, raw))
}

fn store_raw(text_bytes: &mut usize, raw: &RawSnap) -> Body {
    match raw {
        RawSnap::Absent => Body::Absent,
        RawSnap::Unreadable => Body::Unreadable,
        RawSnap::Digest { len, sha256 } => Body::Digest {
            len: *len,
            sha256: hex_encode(sha256),
        },
        RawSnap::Bytes(bytes) => {
            if bytes.len() > VERSION_BUDGET
                || !is_text(bytes)
                || text_bytes.saturating_add(bytes.len()) > LEDGER_BUDGET
            {
                return Body::Digest {
                    len: bytes.len() as u64,
                    sha256: hex_encode(&sha256_bytes(bytes)),
                };
            }
            let Ok(text) = String::from_utf8(bytes.clone()) else {
                return Body::Digest {
                    len: bytes.len() as u64,
                    sha256: hex_encode(&sha256_bytes(bytes)),
                };
            };
            *text_bytes += text.len();
            Body::Text(text)
        }
    }
}

fn release_body(text_bytes: &mut usize, body: &Body) {
    if let Body::Text(text) = body {
        *text_bytes = text_bytes.saturating_sub(text.len());
    }
}

fn diff_text(body: &Body) -> Option<String> {
    match body {
        Body::Absent => Some(String::new()),
        Body::Text(text) => Some(text.clone()),
        Body::Digest { .. } | Body::Unreadable => None,
    }
}

fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

async fn read_snap(ctx: &ToolContext, path: &Path) -> RawSnap {
    if ctx
        .read_guard
        .as_ref()
        .is_some_and(|guard| guard.blocks_read(path, &ctx.read_phase))
    {
        return RawSnap::Unreadable;
    }
    if ctx.files.is_some() {
        return read_snap_backend(ctx, path).await;
    }
    read_snap_local(ctx, path)
}

async fn read_snap_backend(ctx: &ToolContext, path: &Path) -> RawSnap {
    match ctx.read_text_snapshot(path).await {
        Ok(tools::TextSnapshot::Missing) => RawSnap::Absent,
        Ok(tools::TextSnapshot::Present { text, .. }) => snap_from_bytes(text.into_bytes()),
        Err(_) => RawSnap::Unreadable,
    }
}

fn snap_from_bytes(bytes: Vec<u8>) -> RawSnap {
    if bytes.len() > VERSION_BUDGET || !is_text(&bytes) {
        return RawSnap::Digest {
            len: bytes.len() as u64,
            sha256: sha256_bytes(&bytes),
        };
    }
    RawSnap::Bytes(bytes)
}

fn read_snap_local(ctx: &ToolContext, path: &Path) -> RawSnap {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => RawSnap::Absent,
        Err(_) => RawSnap::Unreadable,
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => RawSnap::Unreadable,
        Ok(_) => match ctx.open_guarded(path) {
            Ok(file) => read_limited(file),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => RawSnap::Absent,
            Err(_) => RawSnap::Unreadable,
        },
    }
}

fn read_limited(mut file: std::fs::File) -> RawSnap {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return RawSnap::Unreadable,
        };
        if buf.len() + read > VERSION_BUDGET {
            let mut hasher = Sha256::new();
            hasher.update(&buf);
            hasher.update(&chunk[..read]);
            let mut len = (buf.len() + read) as u64;
            loop {
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        hasher.update(&chunk[..n]);
                        len += n as u64;
                    }
                    Err(_) => return RawSnap::Unreadable,
                }
            }
            return RawSnap::Digest {
                len,
                sha256: hasher.finalize().into(),
            };
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    RawSnap::Bytes(buf)
}

fn snaps_equal(left: &RawSnap, right: &RawSnap) -> bool {
    match (left, right) {
        (RawSnap::Absent, RawSnap::Absent) => true,
        (RawSnap::Bytes(left), RawSnap::Bytes(right)) => left == right,
        (
            RawSnap::Digest {
                len: left_len,
                sha256: left_hash,
            },
            RawSnap::Digest {
                len: right_len,
                sha256: right_hash,
            },
        ) => left_len == right_len && left_hash == right_hash,
        (RawSnap::Bytes(bytes), RawSnap::Digest { len, sha256 })
        | (RawSnap::Digest { len, sha256 }, RawSnap::Bytes(bytes)) => {
            bytes.len() as u64 == *len && sha256_bytes(bytes) == *sha256
        }
        _ => false,
    }
}

fn raw_matches(raw: &RawSnap, body: &Body) -> bool {
    match (raw, body) {
        (RawSnap::Absent, Body::Absent) => true,
        (RawSnap::Bytes(bytes), Body::Text(text)) => bytes.as_slice() == text.as_bytes(),
        (RawSnap::Bytes(bytes), Body::Digest { len, sha256 }) => {
            bytes.len() as u64 == *len && hex_encode(&sha256_bytes(bytes)) == *sha256
        }
        (
            RawSnap::Digest { len, sha256 },
            Body::Digest {
                len: stored,
                sha256: hex,
            },
        ) => len == stored && hex_encode(sha256) == *hex,
        (RawSnap::Digest { len, sha256 }, Body::Text(text)) => {
            text.len() as u64 == *len
                && hex_encode(sha256) == hex_encode(&sha256_bytes(text.as_bytes()))
        }
        _ => false,
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn parse_sha(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        let hi = hex_value(text.as_bytes().get(index * 2).copied()?)?;
        let lo = hex_value(text.as_bytes().get(index * 2 + 1).copied()?)?;
        *byte = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn relative_path(cwd_lex: &Path, cwd_canon: &Path, path: &Path) -> Option<String> {
    let lex = lexical(path);
    if let Some(parts) = parts_under(&lex, cwd_lex) {
        if walk_regular(cwd_lex, &parts) {
            return Some(parts.join("/"));
        }
        return None;
    }
    if let Some(parts) = parts_under(&lex, cwd_canon) {
        if walk_regular(cwd_canon, &parts) {
            return Some(parts.join("/"));
        }
        return None;
    }
    // before_write runs before missing directories exist. /var and /private/var
    // only meet after walking up to an ancestor that canonicalize can see.
    let (ancestor, suffix) = existing_ancestor(&lex)?;
    let canon_ancestor = std::fs::canonicalize(&ancestor).ok()?;
    if !canon_ancestor.starts_with(cwd_canon) {
        return None;
    }
    let mut parts = if canon_ancestor == cwd_canon {
        Vec::new()
    } else {
        parts_under(&canon_ancestor, cwd_canon)?
    };
    parts.extend(suffix);
    // The not-yet-created suffix is accepted only when none of it is a symlink.
    if !walk_regular(cwd_canon, &parts) {
        return None;
    }
    Some(parts.join("/"))
}

fn existing_ancestor(lex: &Path) -> Option<(PathBuf, Vec<String>)> {
    let mut suffix = Vec::new();
    let mut cursor = lex.to_path_buf();
    loop {
        match std::fs::symlink_metadata(&cursor) {
            Ok(_) => {
                if suffix.is_empty() {
                    let name = os_part(cursor.file_name()?)?;
                    let parent = cursor.parent()?.to_path_buf();
                    if parent.as_os_str().is_empty() {
                        return None;
                    }
                    return Some((parent, vec![name]));
                }
                suffix.reverse();
                return Some((cursor, suffix));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let name = os_part(cursor.file_name()?)?;
                suffix.push(name);
                let parent = cursor.parent()?.to_path_buf();
                if parent.as_os_str().is_empty() {
                    return None;
                }
                cursor = parent;
            }
            Err(_) => return None,
        }
    }
}

fn os_part(name: &std::ffi::OsStr) -> Option<String> {
    let name = name.to_str()?.to_string();
    if valid_part(&name) {
        Some(name)
    } else {
        None
    }
}

fn parts_under(path: &Path, root: &Path) -> Option<Vec<String>> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        let name = name.to_str()?.to_string();
        if !valid_part(&name) {
            return None;
        }
        parts.push(name);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn walk_regular(root: &Path, parts: &[String]) -> bool {
    if parts.is_empty() {
        return false;
    }
    let mut cursor = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        cursor.push(part);
        let last = index + 1 == parts.len();
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            Ok(meta) if !last && !meta.is_dir() => return false,
            Ok(meta) if last && !meta.is_file() => return false,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return parts[index..].iter().all(|part| valid_part(part));
            }
            Err(_) => return false,
        }
    }
    true
}

fn valid_rel(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return false;
    }
    let mut any = false;
    for part in path.split('/') {
        if !valid_part(part) {
            return false;
        }
        any = true;
    }
    any
}

fn valid_part(part: &str) -> bool {
    !part.is_empty() && part != "." && part != ".." && part != ".git"
}

fn canonical_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| lexical(cwd))
}

fn lexical(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                _ => stack.push(component),
            },
            other => stack.push(other),
        }
    }
    stack
        .iter()
        .map(|component| component.as_os_str())
        .collect()
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use chat::ChatStateHandle;
    use protocol::{ApiBackend, ConversationResponse, ProviderScope, ToolCall};
    use sampler::{scripted_handle, SamplerConfig, SamplingEvent, ScriptedResponse};
    use tokio::sync::oneshot;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;
    use tools::{
        AtomicPermission, BashEnforcement, ChangesAvailability, FileChangeCall, FileChangeObserver,
        FileChangeStatus, PermissionPolicy, PermissionRule, ReadGuardPhase, ReadPathGuard,
        RuleAction, RuleTool, SessionChangesSnapshot, SessionPolicy, ToolContext,
    };

    use super::{ChangesLedger, RewindRestore};
    use crate::session::{FollowUpRoute, SessionCommand, SessionHandle, TurnOutcome};

    fn call(executor: &str, turn: &str, id: &str) -> FileChangeCall {
        FileChangeCall {
            executor_session_id: executor.to_string(),
            turn_id: turn.to_string(),
            call_id: id.to_string(),
        }
    }

    fn context(dir: &Path, ledger: &Arc<ChangesLedger>, origin: &FileChangeCall) -> ToolContext {
        ToolContext::new(dir.to_path_buf(), CancellationToken::new())
            .with_change_call(origin.clone())
            .with_changes(Arc::clone(ledger) as Arc<dyn FileChangeObserver>)
    }

    async fn commit(
        ledger: &Arc<ChangesLedger>,
        dir: &Path,
        rel: &str,
        next: &str,
        origin: FileChangeCall,
    ) -> bool {
        let path = dir.join(rel);
        let ctx = context(dir, ledger, &origin);
        let token = ledger.before_write(&ctx, &path).await;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, next).unwrap();
        let Some(token) = token else {
            return false;
        };
        ledger.after_write(&ctx, token, true).await;
        true
    }

    async fn until_saved(
        ledger: &ChangesLedger,
        path: &str,
        additions: Option<usize>,
        durable: bool,
    ) -> SessionChangesSnapshot {
        let started = tokio::time::Instant::now();
        loop {
            settled(ledger).await;
            ledger.wait_saves().await;
            tokio::task::yield_now().await;
            ledger.wait_saves().await;
            let snap = ledger.snapshot();
            let ready = snap
                .files
                .iter()
                .any(|file| file.path == path && file.additions == additions);
            if ready && snap.durable == durable && !ledger.has_pending_diff() {
                tokio::task::yield_now().await;
                ledger.wait_saves().await;
                let again = ledger.snapshot();
                let still = again
                    .files
                    .iter()
                    .any(|file| file.path == path && file.additions == additions);
                if still && again.durable == durable && !ledger.has_pending_diff() {
                    return again;
                }
            }
            if started.elapsed() > Duration::from_secs(5) {
                panic!(
                    "changes did not reach {path} additions={additions:?} durable={durable}: {snap:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_diff_computing(ledger: &ChangesLedger) {
        let started = tokio::time::Instant::now();
        while !ledger.diff_computing() {
            if started.elapsed() > Duration::from_secs(5) {
                panic!("diff did not start computing");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn settled(ledger: &ChangesLedger) -> SessionChangesSnapshot {
        let start = tokio::time::Instant::now();
        loop {
            if !ledger.has_pending_diff() {
                return ledger.snapshot();
            }
            if start.elapsed() > Duration::from_secs(5) {
                panic!("diff did not settle: {:?}", ledger.snapshot());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn file<'a>(snap: &'a SessionChangesSnapshot, path: &str) -> &'a tools::FileChangeSnapshot {
        snap.files
            .iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("missing {path} in {snap:?}"))
    }

    #[tokio::test]
    async fn session_changes_net_diff_uses_the_first_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-1".into(), dir.path().to_path_buf());
        let mut events = ledger.subscribe_display();
        let base: String = (1..=10).map(|n| format!("base {n}\n")).collect();
        std::fs::write(dir.path().join("ten.txt"), &base).unwrap();
        let mut added = base.clone();
        added.push_str("session a\nsession b\n");
        assert!(
            commit(
                &ledger,
                dir.path(),
                "ten.txt",
                &added,
                call("parent-1", "t1", "c1")
            )
            .await,
            "confirmed write must be observed"
        );
        let snap = settled(&ledger).await;
        let ten = file(&snap, "ten.txt");
        assert_eq!(ten.status, FileChangeStatus::Modified);
        assert_eq!(ten.additions, Some(2));
        assert_eq!(ten.deletions, Some(0));
        assert_eq!(snap.totals(), Some((2, 0)));

        std::fs::write(dir.path().join("seq.txt"), "A\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "seq.txt",
                "B\n",
                call("parent-1", "t1", "c2")
            )
            .await
        );
        assert!(
            commit(
                &ledger,
                dir.path(),
                "seq.txt",
                "C\n",
                call("parent-1", "t2", "c3")
            )
            .await
        );
        let snap = settled(&ledger).await;
        let seq = file(&snap, "seq.txt");
        assert_eq!(seq.status, FileChangeStatus::Modified);
        assert_eq!(seq.additions, Some(1));
        assert_eq!(seq.deletions, Some(1));
        assert_eq!(file(&snap, "ten.txt").additions, Some(2));
        assert_eq!(snap.totals(), Some((3, 1)));
        assert_eq!(snap.files[0].path, "seq.txt");
        assert_eq!(snap.files[1].path, "ten.txt");

        let mut last = None;
        while let Ok(event) = events.try_recv() {
            assert!(event
                .files
                .iter()
                .all(|item| item.path.chars().count() < 4096));
            last = Some(event);
        }
        assert_eq!(last.as_ref(), Some(&snap));
    }

    #[tokio::test]
    async fn session_changes_zero_net_keeps_the_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-z".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("keep.txt"), "A\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "keep.txt",
                "B\n",
                call("parent-z", "t1", "c1")
            )
            .await
        );
        assert!(
            commit(
                &ledger,
                dir.path(),
                "keep.txt",
                "A\n",
                call("parent-z", "t2", "c2")
            )
            .await
        );
        let hidden = settled(&ledger).await;
        assert!(
            hidden.files.is_empty(),
            "net zero removes the visible row: {hidden:?}"
        );
        assert_eq!(hidden.totals(), Some((0, 0)));

        std::fs::write(dir.path().join("nl.txt"), "hello").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "nl.txt",
                "hello\n",
                call("parent-z", "t3", "c3")
            )
            .await
        );
        let nl = settled(&ledger).await;
        let row = file(&nl, "nl.txt");
        assert_eq!(row.status, FileChangeStatus::Modified);
        assert_eq!(row.additions, Some(1));
        assert_eq!(row.deletions, Some(1));

        assert!(
            commit(
                &ledger,
                dir.path(),
                "empty.txt",
                "",
                call("parent-z", "t4", "c4")
            )
            .await
        );
        let empty = settled(&ledger).await;
        let row = file(&empty, "empty.txt");
        assert_eq!(row.status, FileChangeStatus::Added);
        assert_eq!(row.additions, Some(0));
        assert_eq!(row.deletions, Some(0));

        let bytes = ledger.encode().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["schema"], 1);
        assert_eq!(value["parent_session_id"], "parent-z");
        assert!(value["files"].as_array().unwrap().iter().any(|file| {
            file["path"] == "keep.txt" && file["baseline"].to_string().contains("A\\n")
        }));
        std::fs::write(dir.path().join("keep.txt"), "Z\n").unwrap();
        let restored = ChangesLedger::restore("parent-z", dir.path(), &bytes).unwrap();
        assert!(
            commit(
                &restored,
                dir.path(),
                "keep.txt",
                "C\n",
                call("parent-z", "t5", "c5")
            )
            .await
        );
        let again = settled(&restored).await;
        let row = file(&again, "keep.txt");
        assert_eq!(row.status, FileChangeStatus::Unknown);
        assert_eq!(row.additions, None);
        assert_eq!(row.deletions, None);

        let mut wrong_id = value.clone();
        wrong_id["parent_session_id"] = serde_json::json!("other");
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&wrong_id).unwrap()
            ),
            Err(super::ChangesError::Identity)
        ));
        let mut bad_schema = value.clone();
        bad_schema["schema"] = serde_json::json!(99);
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&bad_schema).unwrap()
            ),
            Err(super::ChangesError::Schema)
        ));
        let mut bad_cwd = value.clone();
        bad_cwd["cwd"] = serde_json::json!("/not/the/workspace");
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&bad_cwd).unwrap()
            ),
            Err(super::ChangesError::Workspace)
        ));
        let mut bad_path = value.clone();
        bad_path["files"][0]["path"] = serde_json::json!("../escape.txt");
        assert!(matches!(
            ChangesLedger::restore(
                "parent-z",
                dir.path(),
                &serde_json::to_vec(&bad_path).unwrap()
            ),
            Err(super::ChangesError::Path)
        ));
    }

    #[tokio::test]
    async fn session_changes_marks_a_broken_chain_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-b".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("chain.txt"), "A\n").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "one\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "chain.txt",
                "B\n",
                call("parent-b", "t1", "c1")
            )
            .await
        );
        assert!(
            commit(
                &ledger,
                dir.path(),
                "ok.txt",
                "one\ntwo\n",
                call("parent-b", "t1", "c2")
            )
            .await
        );
        std::fs::write(dir.path().join("chain.txt"), "Z\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "chain.txt",
                "C\n",
                call("parent-b", "t2", "c3")
            )
            .await
        );
        let snap = settled(&ledger).await;
        let broken = file(&snap, "chain.txt");
        assert_eq!(broken.status, FileChangeStatus::Unknown);
        assert_eq!(broken.additions, None);
        assert_eq!(broken.deletions, None);
        assert_ne!(broken.additions, Some(0));
        let known = file(&snap, "ok.txt");
        assert_eq!(known.status, FileChangeStatus::Modified);
        assert_eq!(known.additions, Some(1));
        assert_eq!(known.deletions, Some(0));
        assert_eq!(snap.totals(), None);

        let bytes = ledger.encode().unwrap();
        std::fs::write(dir.path().join("chain.txt"), "C\n").unwrap();
        let restored = ChangesLedger::restore("parent-b", dir.path(), &bytes).unwrap();
        let snap = settled(&restored).await;
        assert_eq!(file(&snap, "chain.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&snap, "chain.txt").additions, None);
        assert_eq!(file(&snap, "ok.txt").additions, Some(1));
        assert_eq!(snap.totals(), None);
        assert!(
            commit(
                &restored,
                dir.path(),
                "chain.txt",
                "D\n",
                call("parent-b", "t3", "c4")
            )
            .await
        );
        let snap = settled(&restored).await;
        assert_eq!(file(&snap, "chain.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&snap, "chain.txt").additions, None);
        assert_eq!(snap.totals(), None);
    }

    #[tokio::test]
    async fn session_changes_marks_over_budget_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-m".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("small.txt"), "a\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "small.txt",
                "a\nb\n",
                call("parent-m", "t1", "c1")
            )
            .await
        );
        let big = "x".repeat(1024 * 1024 + 1);
        std::fs::write(dir.path().join("big.txt"), "y\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "big.txt",
                &big,
                call("parent-m", "t1", "c2")
            )
            .await
        );
        let snap = settled(&ledger).await;
        let small = file(&snap, "small.txt");
        assert_eq!(small.additions, Some(1));
        assert_eq!(small.deletions, Some(0));
        let big_row = file(&snap, "big.txt");
        assert_eq!(big_row.status, FileChangeStatus::Unknown);
        assert_eq!(big_row.additions, None);
        assert_eq!(big_row.deletions, None);
        assert_eq!(snap.totals(), None);
        let bytes = ledger.encode().unwrap();
        let restored = ChangesLedger::restore("parent-m", dir.path(), &bytes).unwrap();
        let snap = settled(&restored).await;
        assert_eq!(file(&snap, "big.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&snap, "big.txt").additions, None);
        assert_eq!(file(&snap, "small.txt").additions, Some(1));
        assert_eq!(snap.totals(), None);

        let mut hostile: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        hostile["files"][0]["baseline"] = serde_json::json!({
            "kind": "Text",
            "text": "z".repeat(1024 * 1024 + 1)
        });
        assert!(matches!(
            ChangesLedger::restore(
                "parent-m",
                dir.path(),
                &serde_json::to_vec(&hostile).unwrap()
            ),
            Err(super::ChangesError::Budget)
        ));

        let wide = tempfile::tempdir().unwrap();
        let wide_ledger = ChangesLedger::new("parent-w".into(), wide.path().to_path_buf());
        let chunk = "q".repeat(1024 * 1024);
        for index in 0..16 {
            let name = format!("f{index:02}.txt");
            assert!(
                commit(
                    &wide_ledger,
                    wide.path(),
                    &name,
                    &chunk,
                    call("parent-w", "t1", &name)
                )
                .await,
                "{name}"
            );
        }
        let under = settled(&wide_ledger).await;
        assert_eq!(under.files.len(), 16);
        assert!(
            under.totals().is_some(),
            "16 MiB of text is still exact: {under:?}"
        );
        std::fs::write(wide.path().join("overflow.txt"), "s\n").unwrap();
        assert!(
            commit(
                &wide_ledger,
                wide.path(),
                "overflow.txt",
                "t",
                call("parent-w", "t2", "over")
            )
            .await
        );
        let over = settled(&wide_ledger).await;
        assert_eq!(
            file(&over, "overflow.txt").status,
            FileChangeStatus::Unknown
        );
        assert_eq!(file(&over, "overflow.txt").additions, None);
        assert_eq!(file(&over, "f00.txt").additions, Some(1));
        assert_eq!(over.totals(), None);
    }

    #[tokio::test]
    async fn session_changes_ignores_stale_diff_results() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-s".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("n.txt"), "a\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "n.txt",
                "a\nb\n",
                call("parent-s", "t1", "c1")
            )
            .await
        );
        let first = settled(&ledger).await;
        assert_eq!(file(&first, "n.txt").additions, Some(1));
        assert_eq!(file(&first, "n.txt").deletions, Some(0));
        let version = ledger.version_of("n.txt").expect("confirmed version");
        assert!(
            commit(
                &ledger,
                dir.path(),
                "n.txt",
                "a\nb\nc\nd\n",
                call("parent-s", "t2", "c2")
            )
            .await
        );
        let second = settled(&ledger).await;
        assert_eq!(file(&second, "n.txt").additions, Some(3));
        assert_eq!(file(&second, "n.txt").deletions, Some(0));
        ledger.finish_diff("n.txt", version, 1, 0);
        let snap = ledger.snapshot();
        assert_eq!(file(&snap, "n.txt").additions, Some(3));
        assert_eq!(file(&snap, "n.txt").deletions, Some(0));
        assert_eq!(file(&snap, "n.txt").status, FileChangeStatus::Modified);
    }

    #[tokio::test]
    async fn session_changes_same_call_id_in_another_turn_is_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-c".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("f.txt"), "A\n").unwrap();
        let first = call("child-1", "turn-1", "shared");
        assert!(commit(&ledger, dir.path(), "f.txt", "B\n", first.clone()).await);
        let once = settled(&ledger).await;
        assert_eq!(file(&once, "f.txt").additions, Some(1));
        assert_eq!(file(&once, "f.txt").deletions, Some(1));
        let revision = once.revision;
        let ctx = context(dir.path(), &ledger, &first);
        assert!(ledger
            .before_write(&ctx, &dir.path().join("f.txt"))
            .await
            .is_none());
        let replayed = settled(&ledger).await;
        assert_eq!(replayed.revision, revision);
        assert_eq!(file(&replayed, "f.txt").additions, Some(1));

        assert!(
            commit(
                &ledger,
                dir.path(),
                "f.txt",
                "C\nD\n",
                call("child-1", "turn-2", "shared")
            )
            .await
        );
        let other_turn = settled(&ledger).await;
        assert_eq!(file(&other_turn, "f.txt").additions, Some(2));
        assert_eq!(file(&other_turn, "f.txt").deletions, Some(1));
        assert!(other_turn.revision > revision);

        assert!(
            commit(
                &ledger,
                dir.path(),
                "f.txt",
                "C\nD\nE\n",
                call("parent-c", "turn-2", "shared")
            )
            .await
        );
        let other_executor = settled(&ledger).await;
        assert_eq!(file(&other_executor, "f.txt").additions, Some(3));
        assert_eq!(file(&other_executor, "f.txt").deletions, Some(1));
    }

    #[tokio::test]
    async fn session_changes_restored_second_write_pending_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-p".into(), dir.path().to_path_buf());
        std::fs::write(dir.path().join("second.txt"), "A\n").unwrap();
        assert!(
            commit(
                &ledger,
                dir.path(),
                "second.txt",
                "A\nB\n",
                call("parent-p", "t1", "c1")
            )
            .await
        );
        let confirmed = settled(&ledger).await;
        assert_eq!(
            file(&confirmed, "second.txt").status,
            FileChangeStatus::Modified
        );
        assert_eq!(file(&confirmed, "second.txt").additions, Some(1));
        assert_eq!(file(&confirmed, "second.txt").deletions, Some(0));

        let origin = call("parent-p", "t2", "c2");
        let ctx = context(dir.path(), &ledger, &origin);
        let path = dir.path().join("second.txt");
        assert!(ledger.before_write(&ctx, &path).await.is_some());
        let bytes = ledger.encode().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["pending"].as_array().unwrap().len(), 1);

        let restored = ChangesLedger::restore("parent-p", dir.path(), &bytes).unwrap();
        let snap = settled(&restored).await;
        let row = file(&snap, "second.txt");
        assert_eq!(row.status, FileChangeStatus::Unknown);
        assert_eq!(row.additions, None);
        assert_eq!(row.deletions, None);
        assert!(restored.before_write(&ctx, &path).await.is_none());
        let replayed = restored.snapshot();
        assert_eq!(replayed.revision, snap.revision);
        assert_eq!(
            file(&replayed, "second.txt").status,
            FileChangeStatus::Unknown
        );
        assert_eq!(file(&replayed, "second.txt").additions, None);
        assert_eq!(file(&replayed, "second.txt").deletions, None);

        let mut hostile = value;
        hostile["pending"][0]["before"] = serde_json::json!({
            "kind": "Text",
            "text": "z".repeat(1024 * 1024 + 1)
        });
        assert!(matches!(
            ChangesLedger::restore(
                "parent-p",
                dir.path(),
                &serde_json::to_vec(&hostile).unwrap()
            ),
            Err(super::ChangesError::Budget)
        ));
    }

    #[tokio::test]
    async fn session_changes_pending_before_image_does_not_spend_restore_budget() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-budget".into(), dir.path().to_path_buf());
        let chunk = "q".repeat(1024 * 1024);
        for index in 0..16 {
            let name = format!("f{index:02}.txt");
            assert!(
                commit(
                    &ledger,
                    dir.path(),
                    &name,
                    &chunk,
                    call("parent-budget", "t1", &name)
                )
                .await,
                "{name}"
            );
        }
        let full = settled(&ledger).await;
        assert_eq!(file(&full, "f00.txt").additions, Some(1));
        assert_eq!(file(&full, "f01.txt").additions, Some(1));
        assert!(full.totals().is_some(), "16 MiB stays exact: {full:?}");

        let origin = call("parent-budget", "t2", "pending");
        let ctx = context(dir.path(), &ledger, &origin);
        let pending_path = dir.path().join("f00.txt");
        assert!(ledger.before_write(&ctx, &pending_path).await.is_some());
        let bytes = ledger.encode().unwrap();
        {
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let pending_text = value["pending"][0]["before"]["text"]
                .as_str()
                .expect("in-flight before-image is encoded as text");
            assert_eq!(pending_text.len(), 1024 * 1024);
        }
        let restored = ChangesLedger::restore("parent-budget", dir.path(), &bytes)
            .expect("pending before-image must not trip the restore budget");
        let snap = settled(&restored).await;
        assert_eq!(file(&snap, "f00.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&snap, "f00.txt").additions, None);
        assert_eq!(file(&snap, "f00.txt").deletions, None);
        assert_eq!(file(&snap, "f01.txt").additions, Some(1));
        assert!(restored.before_write(&ctx, &pending_path).await.is_none());
        let replayed = restored.snapshot();
        assert_eq!(replayed.revision, snap.revision);
        assert_eq!(file(&replayed, "f00.txt").additions, None);

        assert!(
            commit(
                &restored,
                dir.path(),
                "f01.txt",
                "short\nextra\n",
                call("parent-budget", "t3", "later")
            )
            .await
        );
        let later = settled(&restored).await;
        assert_eq!(file(&later, "f01.txt").status, FileChangeStatus::Added);
        assert_eq!(file(&later, "f01.txt").additions, Some(2));
        assert_eq!(file(&later, "f01.txt").deletions, Some(0));
        assert_eq!(file(&later, "f00.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&later, "f00.txt").additions, None);
    }

    #[tokio::test]
    async fn session_changes_pending_first_write_on_a_full_ledger_stays_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-first".into(), dir.path().to_path_buf());
        let chunk = "q".repeat(1024 * 1024);
        for index in 0..16 {
            let name = format!("f{index:02}.txt");
            assert!(
                commit(
                    &ledger,
                    dir.path(),
                    &name,
                    &chunk,
                    call("parent-first", "t1", &name)
                )
                .await,
                "{name}"
            );
        }
        let full = settled(&ledger).await;
        assert_eq!(file(&full, "f00.txt").additions, Some(1));
        assert_eq!(file(&full, "f15.txt").additions, Some(1));
        assert!(full.totals().is_some(), "16 MiB stays exact: {full:?}");

        let origin = call("parent-first", "t2", "fresh");
        let ctx = context(dir.path(), &ledger, &origin);
        let pending_path = dir.path().join("fresh.txt");
        std::fs::write(&pending_path, "before-image\n").unwrap();
        assert!(ledger.before_write(&ctx, &pending_path).await.is_some());
        let bytes = ledger.encode().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            value["files"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["path"] != "fresh.txt"),
            "first observation is still in flight"
        );
        let pending_text = value["pending"][0]["before"]["text"]
            .as_str()
            .expect("in-flight first before-image is encoded as text");
        assert!(pending_text.len() < 1024 * 1024);
        assert!(pending_text.contains("before-image"));

        let restored = ChangesLedger::restore("parent-first", dir.path(), &bytes)
            .expect("unconfirmed before-image must not drop confirmed rows");
        let snap = settled(&restored).await;
        let pending = file(&snap, "fresh.txt");
        assert_eq!(pending.status, FileChangeStatus::Unknown);
        assert_eq!(pending.additions, None);
        assert_eq!(pending.deletions, None);
        assert_eq!(file(&snap, "f00.txt").additions, Some(1));
        assert_eq!(file(&snap, "f15.txt").additions, Some(1));
        assert_eq!(snap.totals(), None);

        assert!(restored.before_write(&ctx, &pending_path).await.is_none());
        let replayed = restored.snapshot();
        assert_eq!(replayed.revision, snap.revision);
        assert_eq!(
            file(&replayed, "fresh.txt").status,
            FileChangeStatus::Unknown
        );
        assert_eq!(file(&replayed, "fresh.txt").additions, None);

        let restored_text = String::from_utf8(restored.encode().unwrap()).unwrap();
        assert!(
            !restored_text.contains("before-image"),
            "unconfirmed before-image must not stay in the ledger"
        );

        let mut hostile = value;
        hostile["pending"][0]["before"] = serde_json::json!({
            "kind": "Text",
            "text": "z".repeat(1024 * 1024 + 1)
        });
        assert!(matches!(
            ChangesLedger::restore(
                "parent-first",
                dir.path(),
                &serde_json::to_vec(&hostile).unwrap()
            ),
            Err(super::ChangesError::Budget)
        ));
    }

    #[tokio::test]
    async fn session_changes_does_not_store_a_read_blocked_before_image() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "SECRET_BASELINE_LINE\n";
        let written = "AFTER_SECRET_BYTES\n";
        std::fs::write(dir.path().join("secret.txt"), secret).unwrap();
        std::fs::write(dir.path().join("open.txt"), "visible\n").unwrap();
        let ledger = ChangesLedger::new("parent-r".into(), dir.path().to_path_buf());
        let session = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/secret.txt".into()),
            }])
            .unwrap(),
            writable_roots: vec![],
            enforce_workspace_boundary: false,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let origin = call("parent-r", "t1", "secret");
        let ctx = context(dir.path(), &ledger, &origin)
            .with_read_phase(ReadGuardPhase::Preview)
            .with_guards(
                Some(ReadPathGuard::from_policy(
                    &session,
                    dir.path().to_path_buf(),
                )),
                None,
            );
        let secret_path = dir.path().join("secret.txt");
        let token = ledger
            .before_write(&ctx, &secret_path)
            .await
            .expect("a confirmed write is still observed");
        std::fs::write(&secret_path, written).unwrap();
        ledger.after_write(&ctx, token, true).await;
        let snap = settled(&ledger).await;
        let row = file(&snap, "secret.txt");
        assert_eq!(row.status, FileChangeStatus::Unknown);
        assert_eq!(row.additions, None);
        assert_eq!(row.deletions, None);
        let encoded = ledger.encode().unwrap();
        let text = String::from_utf8(encoded.clone()).unwrap();
        assert!(
            !text.contains("SECRET_BASELINE_LINE"),
            "blocked before-image must not enter the ledger"
        );
        assert!(
            !text.contains("AFTER_SECRET_BYTES"),
            "blocked after-image must not enter the ledger"
        );
        let value: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        let stored = value["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["path"] == "secret.txt")
            .expect("secret path is recorded");
        assert_eq!(stored["baseline"]["kind"], "Unreadable");
        assert_eq!(stored["latest"]["kind"], "Unreadable");
        assert_eq!(stored["precise"], false);
        assert!(stored["additions"].is_null());

        assert!(
            commit(
                &ledger,
                dir.path(),
                "open.txt",
                "visible\nnext\n",
                call("parent-r", "t1", "open")
            )
            .await
        );
        let open = settled(&ledger).await;
        assert_eq!(file(&open, "open.txt").status, FileChangeStatus::Modified);
        assert_eq!(file(&open, "open.txt").additions, Some(1));
        assert_eq!(file(&open, "open.txt").deletions, Some(0));
        assert_eq!(file(&open, "secret.txt").additions, None);
    }

    fn canonical_and_symlink_alias() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf)
    {
        let dir = tempfile::tempdir().unwrap();
        let canon = std::fs::canonicalize(dir.path()).unwrap();
        let canon_text = canon.to_string_lossy().into_owned();
        if let Some(rest) = canon_text.strip_prefix("/private") {
            let alias = std::path::PathBuf::from(rest);
            if alias.is_dir() && std::fs::canonicalize(&alias).ok().as_ref() == Some(&canon) {
                return (dir, canon, alias);
            }
        }
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let real_canon = std::fs::canonicalize(&real).unwrap();
        (dir, real_canon, alias)
    }

    #[tokio::test]
    async fn session_changes_observes_workspace_root_file_through_var_alias() {
        let (_dir, canon, alias) = canonical_and_symlink_alias();
        assert!(
            alias.is_dir(),
            "cwd is canonical {}, but {} is not a directory",
            canon.display(),
            alias.display()
        );
        std::fs::write(alias.join("root.txt"), "A\n").unwrap();
        let ledger = ChangesLedger::new("parent-var".into(), canon);
        assert!(
            commit(
                &ledger,
                &alias,
                "root.txt",
                "A\nB\n",
                call("parent-var", "t1", "c1")
            )
            .await,
            "workspace-root file addressed as alias must be observed when cwd is canonical"
        );
        let snap = settled(&ledger).await;
        let row = file(&snap, "root.txt");
        assert_eq!(row.status, FileChangeStatus::Modified);
        assert_eq!(row.additions, Some(1));
        assert_eq!(row.deletions, Some(0));
    }

    #[tokio::test]
    async fn session_changes_observes_alias_path_before_parent_exists() {
        let (_dir, canon, alias) = canonical_and_symlink_alias();
        assert!(
            alias.is_dir(),
            "cwd is canonical {}, but {} is not a directory",
            canon.display(),
            alias.display()
        );
        assert!(
            !alias.join("new-dir").exists(),
            "the parent directory must not exist before before_write"
        );
        let ledger = ChangesLedger::new("parent-var-missing".into(), canon);
        assert!(
            commit(
                &ledger,
                &alias,
                "new-dir/file.txt",
                "A\n",
                call("parent-var-missing", "t1", "c1")
            )
            .await,
            "alias path whose parent does not exist yet must still be observed"
        );
        let snap = settled(&ledger).await;
        assert_eq!(snap.files.len(), 1, "{snap:?}");
        let row = file(&snap, "new-dir/file.txt");
        assert_eq!(row.status, FileChangeStatus::Added);
        assert_eq!(row.additions, Some(1));
        assert_eq!(row.deletions, Some(0));
    }

    fn bash_background_script(command: &str, call_id: &str) -> ScriptedResponse {
        bash_script(command, call_id, 0)
    }

    fn bash_script(command: &str, call_id: &str, block_until_ms: u64) -> ScriptedResponse {
        bash_script_with_args(
            serde_json::json!({ "command": command, "block_until_ms": block_until_ms }),
            call_id,
        )
    }

    fn bash_script_with_args(arguments: serde_json::Value, call_id: &str) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: call_id.into(),
                    name: "bash".into(),
                    arguments: arguments.to_string(),
                }],
            ),
        }])
    }

    fn write_script(path: &str, content: &str, call_id: &str) -> ScriptedResponse {
        let arguments = serde_json::json!({ "path": path, "content": content }).to_string();
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: call_id.into(),
                    name: "write_file".into(),
                    arguments,
                }],
            ),
        }])
    }

    fn text_script(text: &str) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, Vec::<ToolCall>::new()),
        }])
    }

    fn wiring() -> crate::SessionWiring {
        crate::SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test",
        ))
    }

    async fn open_new(cwd: &Path, scripts: Vec<ScriptedResponse>) -> SessionHandle {
        let chat = ChatStateHandle::spawn(cwd.join("parent.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(scripts);
        crate::AgentHost::new_session_with_handles(
            cwd.to_path_buf(),
            sampler,
            chat,
            Arc::new(AtomicPermission::allow_all()),
            wiring(),
        )
    }

    /// Shutdown replies before the actor drops its history-writer clone.
    async fn wait_history_writer_released(path: &Path) {
        let started = std::time::Instant::now();
        loop {
            match chat::SessionWriteLease::acquire(path) {
                Ok(lease) => {
                    drop(lease);
                    return;
                }
                Err(chat::ChatError::WriterActive)
                    if started.elapsed() < Duration::from_secs(5) =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("history writer did not release {path:?}: {error}"),
            }
        }
    }

    async fn open_resume(cwd: &Path, scripts: Vec<ScriptedResponse>) -> SessionHandle {
        let (sampler, _) = scripted_handle(scripts);
        let scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", "test");
        crate::AgentHost::new_session_with_max_turns(
            cwd.to_path_buf(),
            SamplerConfig {
                base_url: "https://example.invalid/v1".into(),
                api_key: None,
                model: "test".into(),
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: protocol::AuthScheme::None,
                headers: Vec::new(),
                header_values: Default::default(),
                query_params: Vec::new(),
                context_window: 256_000,
                context_window_overridden: true,
                max_completion_tokens: 1024,
                max_completion_tokens_overridden: true,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: true,
                auto_compact_threshold_percent: 85,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: true,
                accepts_images: false,
                generation: 0,
                provider_scope: scope.clone(),
            },
            Arc::new(AtomicPermission::allow_all()),
            Some(cwd.join("parent.jsonl")),
            None,
            wiring().with_sampler_override(sampler),
        )
        .await
        .expect("resume session")
    }

    async fn prompt(handle: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: id.into(),
            text: text.into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
        });
        timeout(Duration::from_secs(5), rx)
            .await
            .expect("prompt timed out")
            .expect("prompt reply")
    }

    async fn ready_changes(handle: &SessionHandle) -> SessionChangesSnapshot {
        let start = tokio::time::Instant::now();
        loop {
            let snap = handle.changes();
            if snap.availability == ChangesAvailability::Ready
                && snap.durable
                && snap.files.iter().all(|file| {
                    file.status == FileChangeStatus::Unknown
                        || (file.additions.is_some() && file.deletions.is_some())
                })
            {
                return snap;
            }
            if start.elapsed() > Duration::from_secs(5) {
                panic!("changes did not become durable: {snap:?}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn turn_diff_does_not_attribute_unrelated_editor_changes_to_bash() {
        let workspace = tempfile::tempdir().unwrap();
        let control = tempfile::tempdir().unwrap();
        let started = control.path().join("started");
        let release = control.path().join("release");
        let command = format!(
            "printf 'started' > \"{}\"; while [ ! -f \"{}\" ]; do :; done; printf 'code\\n' > bash.rs",
            started.display(),
            release.display()
        );
        let handle = Arc::new(
            open_new(
                workspace.path(),
                vec![bash_script(&command, "bash", 5000), text_script("done")],
            )
            .await,
        );
        let active = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { prompt(&handle, "p1", "run bash").await }
        });
        timeout(Duration::from_secs(4), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(workspace.path().join("editor.rs"), "editor\n").unwrap();
        std::fs::write(release, "").unwrap();
        assert!(matches!(
            active.await.unwrap(),
            TurnOutcome::Completed { .. }
        ));
        let snapshot = handle.subscribe_turn_diff().borrow().clone();
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("bash.rs")).unwrap(),
            "code\n"
        );
        assert_eq!(
            snapshot.availability,
            ChangesAvailability::Ready,
            "{snapshot:?}"
        );
        assert_eq!(snapshot.files.len(), 1, "{snapshot:?}");
        assert_eq!(snapshot.files[0].path, "bash.rs");
        assert_eq!(snapshot.totals(), Some((1, 0)));
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_marks_editor_replacement_of_a_shell_target_incomplete() {
        let workspace = tempfile::tempdir().unwrap();
        let control = tempfile::tempdir().unwrap();
        let release = control.path().join("release");
        let target = workspace.path().join("target.rs");
        let command = format!(
            "printf 'bash\\n' > target.rs; while [ ! -f \"{}\" ]; do :; done",
            release.display(),
        );
        let handle = Arc::new(
            open_new(
                workspace.path(),
                vec![bash_script(&command, "bash", 5000), text_script("done")],
            )
            .await,
        );
        let active = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { prompt(&handle, "p1", "run bash").await }
        });
        timeout(Duration::from_secs(4), async {
            while std::fs::read(&target).ok().as_deref() != Some(b"bash\n") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(target, "from editor\n").unwrap();
        std::fs::write(release, "").unwrap();
        assert!(matches!(
            active.await.unwrap(),
            TurnOutcome::Completed { .. }
        ));
        let snapshot = handle.subscribe_turn_diff().borrow().clone();
        assert_eq!(
            snapshot.availability,
            ChangesAvailability::Unavailable,
            "{snapshot:?}"
        );
        assert!(snapshot.files.is_empty(), "{snapshot:?}");
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_requires_the_shell_to_execute_the_planned_redirect() {
        for (target, timed_out) in [
            ("target.rs", true),
            ("target.rs/", false),
            ("missing/file.rs", false),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            let control = tempfile::tempdir().unwrap();
            let started = control.path().join("started");
            let release = control.path().join("release");
            let wait = format!(
                "printf started > \"{}\"; while [ ! -f \"{}\" ]; do :; done",
                started.display(),
                release.display()
            );
            let command = if timed_out {
                format!("{wait}; printf 'code\\n' > {target}")
            } else {
                format!("printf 'code\\n' > {target}; {wait}; printf 'own\\n' > real.rs")
            };
            let script = if timed_out {
                bash_script_with_args(
                    serde_json::json!({ "command": command, "timeout": 1000 }),
                    "bash",
                )
            } else {
                bash_script(&command, "bash", 5000)
            };
            let handle =
                Arc::new(open_new(workspace.path(), vec![script, text_script("done")]).await);
            let active = tokio::spawn({
                let handle = Arc::clone(&handle);
                async move { prompt(&handle, "p1", "run bash").await }
            });
            timeout(Duration::from_secs(4), async {
                while !started.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let editor = workspace.path().join(target.trim_end_matches('/'));
            std::fs::create_dir_all(editor.parent().unwrap()).unwrap();
            std::fs::write(editor, "code\n").unwrap();
            if !timed_out {
                std::fs::write(release, "").unwrap();
            }
            assert!(matches!(
                active.await.unwrap(),
                TurnOutcome::Completed { .. }
            ));
            let snapshot = handle.subscribe_turn_diff().borrow().clone();
            assert_eq!(
                snapshot.availability,
                ChangesAvailability::Unavailable,
                "{target}: {snapshot:?}"
            );
            assert!(snapshot.files.is_empty(), "{target}: {snapshot:?}");
            handle.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn turn_diff_does_not_count_case_aliases_as_distinct_shell_targets() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("lower.rs"), "old\n").unwrap();
        let aliases = cwd.join("LOWER.rs").exists();
        let handle = open_new(
            cwd,
            vec![
                bash_script(
                    "printf 'new\\n' > lower.rs; printf 'new\\n' > LOWER.rs",
                    "bash",
                    5000,
                ),
                text_script("done"),
            ],
        )
        .await;
        assert!(matches!(
            prompt(&handle, "p1", "run bash").await,
            TurnOutcome::Completed { .. }
        ));
        let snapshot = handle.subscribe_turn_diff().borrow().clone();
        if aliases {
            assert!(snapshot.files.len() <= 1, "{snapshot:?}");
            assert_eq!(snapshot.availability, ChangesAvailability::Unavailable);
        } else if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert_eq!(snapshot.files.len(), 2, "{snapshot:?}");
            assert_eq!(snapshot.totals(), Some((2, 1)));
        }
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_preserves_execution_with_opaque_shell_writes() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let handle = open_new(
            cwd,
            vec![
                bash_script("sh -c 'printf text > opaque.rs'", "bash", 5000),
                text_script("done"),
            ],
        )
        .await;
        assert!(matches!(
            prompt(&handle, "p1", "run bash").await,
            TurnOutcome::Completed { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(cwd.join("opaque.rs")).unwrap(),
            "text"
        );
        let snapshot = handle.subscribe_turn_diff().borrow().clone();
        assert_eq!(
            snapshot.availability,
            ChangesAvailability::Unavailable,
            "{snapshot:?}"
        );
        assert!(snapshot.files.is_empty(), "{snapshot:?}");
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_includes_bash_writes_to_tracked_ignored_files() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        git(&["init", "-q"]);
        std::fs::create_dir(cwd.join("generated")).unwrap();
        std::fs::write(cwd.join(".gitignore"), "generated/\n").unwrap();
        std::fs::write(cwd.join("generated/tracked.rs"), "old\n").unwrap();
        git(&["add", "-f", "generated/tracked.rs"]);
        assert_eq!(git(&["ls-files"]), b"generated/tracked.rs\n");
        let handle = open_new(
            cwd,
            vec![
                bash_script("printf 'new\\n' >> generated/tracked.rs", "bash", 5000),
                text_script("done"),
            ],
        )
        .await;
        assert!(matches!(
            prompt(&handle, "p1", "edit the file").await,
            TurnOutcome::Completed { .. }
        ));
        let snapshot = handle.subscribe_turn_diff().borrow().clone();
        assert_eq!(snapshot.files.len(), 1, "{snapshot:?}");
        assert_eq!(snapshot.files[0].path, "generated/tracked.rs");
        assert_eq!(snapshot.totals(), Some((1, 0)));
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_counts_bash_after_file_tool_writes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join(".gitignore"), "tracked.rs\n").unwrap();
        let handle = open_new(
            cwd,
            vec![
                write_script("tracked.rs", "fn first() {}\n", "write"),
                bash_script(
                    "printf '%s\\n' 'fn second() {}' >> tracked.rs; printf '%s\\n' 'fn new() {}' > shell-only.rs",
                    "bash",
                    5000,
                ),
                text_script("done"),
            ],
        )
        .await;
        assert!(matches!(
            prompt(&handle, "p1", "write files").await,
            TurnOutcome::Completed { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(cwd.join("tracked.rs")).unwrap(),
            "fn first() {}\nfn second() {}\n"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("shell-only.rs")).unwrap(),
            "fn new() {}\n"
        );
        let mut updates = handle.subscribe_turn_diff();
        let snapshot = timeout(
            Duration::from_secs(5),
            updates.wait_for(|snapshot| !snapshot.files.is_empty() && snapshot.totals().is_some()),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        assert_eq!(snapshot.files.len(), 2, "{snapshot:?}");
        assert_eq!(snapshot.totals(), Some((3, 0)), "{snapshot:?}");
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_records_background_bash_after_it_exits() {
        let dir = tempfile::tempdir().unwrap();
        let control = tempfile::tempdir().unwrap();
        let signal = control.path().join("continue");
        let cwd = dir.path();
        let command = format!(
            "while [ ! -f \"{}\" ]; do :; done; printf 'from bash\\n' > late.rs; exit 1",
            signal.display()
        );
        let handle = open_new(
            cwd,
            vec![
                bash_background_script(&command, "bash"),
                text_script("running"),
                text_script("next"),
            ],
        )
        .await;
        for id in ["p1", "p2"] {
            assert!(matches!(
                prompt(&handle, id, "continue").await,
                TurnOutcome::Completed { .. }
            ));
        }
        assert!(!cwd.join("late.rs").exists());
        std::fs::write(signal, "go").unwrap();
        let ledger = handle.changes_ledger().unwrap();
        let saved = timeout(Duration::from_secs(5), async {
            loop {
                let report = ledger.lock().turn_history.report(1).cloned();
                if let Some(report) = report.filter(|report| !report.files.is_empty()) {
                    break report;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(saved.turn_id, "p1");
        assert_eq!(saved.files.len(), 1);
        assert_eq!(saved.files[0].path, "late.rs");
        assert_eq!(saved.files[0].additions, Some(1));
        assert!(handle.subscribe_turn_diff().borrow().files.is_empty());
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_restores_latest_round_without_session_totals() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let handle = open_new(
            cwd,
            vec![
                write_script("first.rs", "one\ntwo\n", "first"),
                text_script("first"),
                write_script("second.rs", "one\n", "second"),
                text_script("second"),
            ],
        )
        .await;
        for id in ["p1", "p2"] {
            assert!(matches!(
                prompt(&handle, id, "write").await,
                TurnOutcome::Completed { .. }
            ));
        }
        let mut updates = handle.subscribe_turn_diff();
        timeout(
            Duration::from_secs(5),
            updates.wait_for(|snapshot| {
                snapshot.turn_id.as_deref() == Some("p2") && snapshot.totals() == Some((1, 0))
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let path = handle.session_path();
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        wait_history_writer_released(&path).await;

        let resumed = open_resume(cwd, Vec::new()).await;
        let snapshot = resumed.subscribe_turn_diff().borrow().clone();
        assert_eq!(snapshot.turn_id.as_deref(), Some("p2"));
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].path, "second.rs");
        assert_eq!(snapshot.totals(), Some((1, 0)));
        assert_eq!(ready_changes(&resumed).await.totals(), Some((3, 0)));
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_persists_new_reports_in_legacy_sessions_without_a_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = cwd.join("parent.jsonl");
        std::fs::write(&path, "{\"schema_version\":2}\n").unwrap();

        let mut previous = None;
        for (id, filename, content, additions) in [
            ("p1", "first.rs", "one\ntwo\n", 2),
            ("p2", "second.rs", "three\n", 1),
        ] {
            let handle = open_resume(
                cwd,
                vec![write_script(filename, content, id), text_script("done")],
            )
            .await;
            assert_eq!(
                handle.changes().availability,
                ChangesAvailability::Unavailable
            );
            let before = handle.subscribe_turn_diff().borrow().clone();
            assert_eq!(before.turn_id.as_deref(), previous);
            if previous.is_none() {
                assert!(chat::read_changes_bytes(&path).unwrap().is_none());
            } else {
                assert_eq!(before.files[0].path, "first.rs");
                assert_eq!(before.totals(), Some((2, 0)));
            }

            assert!(matches!(
                prompt(&handle, id, "write").await,
                TurnOutcome::Completed { .. }
            ));
            let live = handle.subscribe_turn_diff().borrow().clone();
            assert_eq!(live.turn_id.as_deref(), Some(id));
            assert_eq!(live.files.len(), 1);
            assert_eq!(live.files[0].path, filename);
            assert_eq!(live.totals(), Some((additions, 0)));
            assert_eq!(
                handle.changes().availability,
                ChangesAvailability::Unavailable
            );

            handle.shutdown().await.unwrap();
            handle.shutdown_history().await.unwrap();
            drop(handle);
            wait_history_writer_released(&path).await;
            previous = Some(id);
        }

        let reopened = open_resume(cwd, Vec::new()).await;
        let snapshot = reopened.subscribe_turn_diff().borrow().clone();
        assert_eq!(snapshot.turn_id.as_deref(), Some("p2"));
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].path, "second.rs");
        assert_eq!(snapshot.totals(), Some((1, 0)));
        assert_eq!(
            reopened.changes().availability,
            ChangesAvailability::Unavailable
        );
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_uses_each_prompts_net_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(cwd.join("note.txt"), "original\n").unwrap();
        let handle = open_new(
            &cwd,
            vec![
                write_script("note.txt", "one\ntwo\n", "c1"),
                write_script("note.txt", "one\ntwo\nthree\n", "c2"),
                text_script("first"),
                write_script("note.txt", "one\n", "c3"),
                text_script("second"),
                text_script("no changes"),
            ],
        )
        .await;
        let mut updates = handle.subscribe_turn_diff();
        assert!(updates.borrow().files.is_empty());

        for (id, expected) in [("p1", (3, 1)), ("p2", (0, 2)), ("p3", (0, 0))] {
            // The write tool requires a fresh read of an existing path. An @
            // mention injects that read before the first write of each turn.
            let outcome = prompt(&handle, id, "edit @note.txt").await;
            assert!(
                matches!(outcome, TurnOutcome::Completed { .. }),
                "{outcome:?}"
            );
            let snapshot = timeout(Duration::from_secs(5), async {
                loop {
                    let snapshot = updates.borrow_and_update().clone();
                    if snapshot.turn_id.as_deref() == Some(id)
                        && snapshot.files.len() == usize::from(id != "p3")
                        && snapshot.totals().is_some()
                    {
                        break snapshot;
                    }
                    updates.changed().await.unwrap();
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing settled diff for {id}: {:?}", updates.borrow()));
            assert_eq!(snapshot.totals(), Some(expected), "{snapshot:?}");
        }
        assert_eq!(ready_changes(&handle).await.totals(), Some((1, 1)));
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn turn_diff_keeps_late_writes_in_the_original_parent_turn() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("parent.jsonl");
        let ledger =
            ChangesLedger::open_new("parent".into(), dir.path().to_path_buf(), session.clone())
                .await;
        let old_guard = ledger.begin_turn_diff("parent", "old").unwrap();
        let old_path = dir.path().join("old.txt");
        let old_ctx = context(dir.path(), &ledger, &call("child", "child-turn", "a"));
        let old_token = ledger.before_write(&old_ctx, &old_path).await.unwrap();
        assert!(ledger.begin_turn_diff("child", "child-turn").is_none());

        let new_guard = ledger.begin_turn_diff("parent", "new").unwrap();
        drop(old_guard);
        std::fs::write(&old_path, "old\n").unwrap();
        ledger.after_write(&old_ctx, old_token, true).await;
        let mut updates = ledger.subscribe_turn_diff();
        assert_eq!(updates.borrow().turn_id.as_deref(), Some("new"));
        assert!(updates.borrow().files.is_empty());
        let bytes = chat::read_changes_bytes(&session).unwrap().unwrap();
        let history = super::decode_bytes(&bytes, "parent", &ledger.cwd_canon)
            .unwrap()
            .turn_history;
        let original = history.report(1).unwrap();
        assert_eq!(original.turn_id, "old");
        assert_eq!(original.files.len(), 1);
        assert_eq!(original.files[0].path, "old.txt");
        assert_eq!(original.files[0].additions, Some(1));
        assert!(
            commit(
                &ledger,
                dir.path(),
                "new.txt",
                "new\n",
                call("child", "child-turn", "b")
            )
            .await
        );
        timeout(Duration::from_secs(5), async {
            while updates.borrow_and_update().totals() != Some((1, 0)) {
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(updates.borrow().files[0].path, "new.txt");

        drop(new_guard);
        assert!(
            commit(
                &ledger,
                dir.path(),
                "later.txt",
                "later\n",
                call("child", "child-turn", "c")
            )
            .await
        );
        assert_eq!(updates.borrow().files.len(), 1);
        assert_eq!(settled(&ledger).await.files.len(), 3);
    }

    #[tokio::test]
    async fn session_changes_resume_keeps_original_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let handle = open_new(
            &cwd,
            vec![
                write_script("note.txt", "one\ntwo\n", "c1"),
                text_script("wrote"),
            ],
        )
        .await;
        let outcome = prompt(&handle, "p1", "write").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let first = ready_changes(&handle).await;
        assert_eq!(file(&first, "note.txt").status, FileChangeStatus::Added);
        assert_eq!(file(&first, "note.txt").additions, Some(2));
        assert_eq!(first.totals(), Some((2, 0)));
        let path = handle.session_path();
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);

        let resumed = open_resume(
            &cwd,
            vec![
                write_script("note.txt", "one\n", "c2"),
                text_script("again"),
            ],
        )
        .await;
        let loaded = ready_changes(&resumed).await;
        assert_eq!(loaded.parent_session_id, "parent");
        assert_eq!(file(&loaded, "note.txt").status, FileChangeStatus::Added);
        assert_eq!(file(&loaded, "note.txt").additions, Some(2));
        assert_eq!(loaded.totals(), Some((2, 0)));
        let outcome = prompt(&resumed, "p2", "edit @note.txt").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let next = ready_changes(&resumed).await;
        let note = file(&next, "note.txt");
        assert_eq!(note.status, FileChangeStatus::Added);
        assert_eq!(note.additions, Some(1));
        assert_eq!(note.deletions, Some(0));
        assert_eq!(next.totals(), Some((1, 0)));
        assert_eq!(resumed.session_path(), path);
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_resume_keeps_zero_net_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(cwd.join("keep.txt"), "base\n").unwrap();
        let handle = open_new(
            &cwd,
            vec![
                write_script("keep.txt", "mid\n", "c1"),
                write_script("keep.txt", "base\n", "c2"),
                text_script("back"),
            ],
        )
        .await;
        let outcome = prompt(&handle, "p1", "edit @keep.txt").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let snap = handle.changes();
        assert!(
            snap.files.iter().all(|item| item.path != "keep.txt"),
            "{snap:?}"
        );
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);

        let bytes = chat::read_changes_bytes(&cwd.join("parent.jsonl"))
            .unwrap()
            .expect("zero-net baseline is durable");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let saved = value["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == "keep.txt")
            .expect("baseline row");
        assert_eq!(saved["baseline"]["text"], "base\n");
        assert_eq!(saved["visible"], false);

        let resumed = open_resume(
            &cwd,
            vec![write_script("keep.txt", "mid\n", "c3"), text_script("mid")],
        )
        .await;
        let loaded = resumed.changes();
        assert!(loaded.files.is_empty(), "{loaded:?}");
        let outcome = prompt(&resumed, "p2", "again @keep.txt").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let next = ready_changes(&resumed).await;
        let row = file(&next, "keep.txt");
        assert_eq!(row.status, FileChangeStatus::Modified);
        assert_eq!(row.additions, Some(1));
        assert_eq!(row.deletions, Some(1));
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_resume_recomputes_pending_diff() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let handle = open_new(
            &cwd,
            vec![
                write_script("diff.txt", "a\nb\n", "c1"),
                text_script("wrote"),
            ],
        )
        .await;
        handle
            .changes_ledger()
            .expect("ledger")
            .hold_diffs_for_test(true);
        let outcome = prompt(&handle, "p1", "write").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let bytes = chat::read_changes_bytes(&handle.session_path())
            .unwrap()
            .expect("confirmed version saved before the diff");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let saved = &value["files"][0];
        assert_eq!(saved["path"], "diff.txt");
        assert_eq!(saved["diff_ready"], false);
        assert!(saved["additions"].is_null());
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);

        let resumed = open_resume(&cwd, Vec::new()).await;
        let start = tokio::time::Instant::now();
        let loaded = loop {
            let snap = resumed.changes();
            if snap
                .files
                .iter()
                .any(|item| item.path == "diff.txt" && item.status == FileChangeStatus::Added)
            {
                break snap;
            }
            if start.elapsed() > Duration::from_secs(5) {
                panic!("pending diff was not recomputed: {snap:?}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let row = file(&loaded, "diff.txt");
        assert_eq!(row.status, FileChangeStatus::Added);
        assert_eq!(row.additions, Some(2));
        assert_eq!(row.deletions, Some(0));
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_resume_pending_write_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let handle = open_new(&cwd, Vec::new()).await;
        let ledger = handle.changes_ledger().expect("ledger");
        let path = cwd.join("pending.txt");
        let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_change_call(call("parent", "t1", "c1"));
        {
            let _token = ledger.before_write(&ctx, &path).await.expect("pending");
            std::fs::write(&path, "disk\ncontents\n").unwrap();
        }
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        drop(ledger);

        let resumed = open_resume(&cwd, Vec::new()).await;
        let snap = resumed.changes();
        let row = file(&snap, "pending.txt");
        assert_eq!(row.status, FileChangeStatus::Unknown);
        assert_eq!(row.additions, None);
        assert_eq!(row.deletions, None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "disk\ncontents\n");
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_invalid_store_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let sidecar = chat::changes_path_for(&session);
        std::fs::write(&sidecar, b"not-json").unwrap();
        let before = std::fs::read(&sidecar).unwrap();
        let resumed = open_resume(
            &cwd,
            vec![write_script("x.txt", "nope\n", "c1"), text_script("x")],
        )
        .await;
        let snap = resumed.changes();
        assert_eq!(snap.availability, ChangesAvailability::Unavailable);
        assert!(snap.files.is_empty(), "{snap:?}");
        let outcome = prompt(&resumed, "p1", "write").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read(&sidecar).unwrap(), before);
        assert_eq!(
            resumed.changes().availability,
            ChangesAvailability::Unavailable
        );
        resumed.shutdown().await.unwrap();

        let missing = tempfile::tempdir().unwrap();
        let missing_cwd = std::fs::canonicalize(missing.path()).unwrap();
        std::fs::write(missing_cwd.join("parent.jsonl"), "{\"schema_version\":2}\n").unwrap();
        let opened = open_resume(&missing_cwd, Vec::new()).await;
        assert_eq!(
            opened.changes().availability,
            ChangesAvailability::Unavailable
        );
        assert!(chat::read_changes_bytes(&opened.session_path())
            .unwrap()
            .is_none());
        opened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_parent_and_children_share_durable_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let parent = open_new(
            &cwd,
            vec![
                write_script("shared.txt", "parent\n", "c1"),
                text_script("wrote"),
            ],
        )
        .await;
        let outcome = prompt(&parent, "p1", "write").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let first = ready_changes(&parent).await;
        assert_eq!(file(&first, "shared.txt").additions, Some(1));
        let config = parent.snapshot_for_subagent().await.expect("child config");
        let factory = crate::ChildSessionFactory::new(parent.permission(), cwd.join("children"))
            .with_changes(parent.changes_ledger().expect("ledger"));
        let make_req = |path: &str, cfg| crate::SpawnRequest {
            parent_cache_lineage: Default::default(),
            parent_cache_seed: None,
            parent_config: cfg,
            parent_origins: crate::subagents::SubagentOrigins::default(),
            parent_items: Vec::new(),
            parent_is_mid_turn: false,
            parent_session_path: parent.session_path(),
            parent_session_id: parent.session_id(),
            parent_path: "/root".into(),
            root_session_id: parent.session_id(),
            agent_path: path.into(),
            initial_task: "child".into(),
            agent_type: None,
            fork_turns: tools::ForkTurns::None,
            fork_surface: None,
            model: None,
            reasoning_effort: None,
            role_catalog: agent::RoleCatalog::builtin(),
            shared_role_catalog: None,
            default_thinking_level: protocol::ThinkingLevel::Medium,
            live_root_policy: None,
            caller_taint: None,
            inbox_drainer: None,
            waiting_counter: None,
            child_control_slot: None,
        };
        let (child, _) = factory
            .create(make_req("/root/child_a", config.clone()))
            .await
            .expect("child");
        let (child_b, _) = factory
            .create(make_req("/root/child_b", config))
            .await
            .expect("second child");
        assert_ne!(child.session_id(), parent.session_id());
        assert_ne!(child_b.session_id(), parent.session_id());
        assert_ne!(child.session_id(), child_b.session_id());
        assert!(Arc::ptr_eq(
            &parent.changes_ledger().expect("parent ledger"),
            &child.changes_ledger().expect("child ledger"),
        ));
        assert!(Arc::ptr_eq(
            &parent.changes_ledger().expect("parent ledger"),
            &child_b.changes_ledger().expect("second ledger"),
        ));
        let ledger = child.changes_ledger().expect("ledger");
        assert!(
            commit(
                &ledger,
                &cwd,
                "shared.txt",
                "parent\nchild\n",
                call(&child.session_id(), "1", "child-1"),
            )
            .await
        );
        let absolute = cwd.join("shared.txt");
        assert!(absolute.is_absolute());
        assert!(
            commit(
                &ledger,
                &cwd,
                absolute.to_str().expect("utf8 path"),
                "parent\nchild\nabsolute\n",
                call(&child_b.session_id(), "1", "child-2"),
            )
            .await
        );
        let snap = settled(&ledger).await;
        assert_eq!(snap.files.len(), 1, "{snap:?}");
        assert!(
            snap.files.iter().all(|row| row.path == "shared.txt"),
            "relative and absolute writes became two rows: {snap:?}"
        );
        assert_eq!(file(&snap, "shared.txt").status, FileChangeStatus::Added);
        assert_eq!(file(&snap, "shared.txt").additions, Some(3));
        assert_eq!(parent.changes().files.len(), 1);
        assert_eq!(
            disk_paths(&parent.session_path()),
            vec!["shared.txt".to_string()]
        );
        child_b.shutdown().await.unwrap();
        child.shutdown().await.unwrap();
        parent.shutdown().await.unwrap();
        let parent_path = parent.session_path();
        let child_path = child.session_path();
        let child_b_path = child_b.session_path();
        drop(ledger);
        drop(child_b);
        drop(child);
        drop(parent);
        wait_history_writer_released(&child_b_path).await;
        wait_history_writer_released(&child_path).await;
        wait_history_writer_released(&parent_path).await;
        let resumed = open_resume(&cwd, Vec::new()).await;
        let loaded = ready_changes(&resumed).await;
        assert_eq!(loaded.files.len(), 1, "{loaded:?}");
        assert_eq!(file(&loaded, "shared.txt").additions, Some(3));
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_old_parent_cannot_overwrite_current_view() {
        let older = tempfile::tempdir().unwrap();
        let older_cwd = std::fs::canonicalize(older.path()).unwrap();
        let parent = open_new(
            &older_cwd,
            vec![write_script("kept.txt", "old\n", "c1"), text_script("old")],
        )
        .await;
        assert!(matches!(
            prompt(&parent, "p1", "write").await,
            TurnOutcome::Completed { .. }
        ));
        let saved = ready_changes(&parent).await;
        assert_eq!(file(&saved, "kept.txt").additions, Some(1));
        let mut old_events = parent.changes_ledger().expect("ledger").subscribe_display();

        let newer = tempfile::tempdir().unwrap();
        let newer_cwd = std::fs::canonicalize(newer.path()).unwrap();
        let switched = open_new(&newer_cwd, Vec::new()).await;
        let current = switched.changes();
        assert!(current.files.is_empty(), "{current:?}");
        assert!(
            commit(
                &parent.changes_ledger().expect("ledger"),
                &older_cwd,
                "kept.txt",
                "old\nmore\n",
                call("parent", "2", "c2"),
            )
            .await
        );
        let parent_snap = settled(&parent.changes_ledger().expect("ledger")).await;
        assert_eq!(file(&parent_snap, "kept.txt").additions, Some(2));
        assert!(
            switched.changes().files.is_empty(),
            "old parent updated the new view"
        );
        let _ = old_events.try_recv();
        let bytes = chat::read_changes_bytes(&parent.session_path())
            .unwrap()
            .expect("old ledger saved");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "kept.txt"));
        assert!(chat::read_changes_bytes(&switched.session_path())
            .unwrap()
            .is_some_and(|bytes| !std::str::from_utf8(&bytes)
                .unwrap_or("")
                .contains("kept.txt")));

        let broken = tempfile::tempdir().unwrap();
        let broken_cwd = std::fs::canonicalize(broken.path()).unwrap();
        let broken_session = broken_cwd.join("parent.jsonl");
        std::fs::write(&broken_session, "{\"schema_version\":2}\n").unwrap();
        std::fs::write(chat::changes_path_for(&broken_session), b"{").unwrap();
        let failed = crate::AgentHost::new_session_with_max_turns(
            broken_cwd,
            SamplerConfig {
                base_url: "https://example.invalid/v1".into(),
                api_key: None,
                model: "test".into(),
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: protocol::AuthScheme::None,
                headers: Vec::new(),
                header_values: Default::default(),
                query_params: Vec::new(),
                context_window: 8_192,
                context_window_overridden: true,
                max_completion_tokens: 128,
                max_completion_tokens_overridden: true,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: true,
                auto_compact_threshold_percent: 85,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: true,
                accepts_images: false,
                generation: 0,
                provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "test"),
            },
            Arc::new(AtomicPermission::allow_all()),
            Some(broken_session.clone()),
            None,
            wiring(),
        )
        .await
        .expect("failed resume still returns a handle");
        assert_eq!(
            failed.changes().availability,
            ChangesAvailability::Unavailable
        );
        assert_eq!(parent.changes().files.len(), 1);
        assert_eq!(
            std::fs::read(chat::changes_path_for(&broken_session)).unwrap(),
            b"{"
        );
        failed.shutdown().await.unwrap();
        switched.shutdown().await.unwrap();
        parent.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_rewind_follows_restored_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(cwd.join("a.txt"), "base\n").unwrap();
        std::fs::write(cwd.join("b.txt"), "stay\n").unwrap();
        let handle = open_new(
            &cwd,
            vec![
                write_script("a.txt", "next\n", "c1"),
                write_script("b.txt", "changed\n", "c2"),
                text_script("wrote"),
            ],
        )
        .await;
        assert!(matches!(
            prompt(&handle, "p1", "write @a.txt @b.txt").await,
            TurnOutcome::Completed { .. }
        ));
        let before = ready_changes(&handle).await;
        assert_eq!(before.files.len(), 2, "{before:?}");
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Rewind {
            target: None,
            respond_to: tx,
        });
        let report = timeout(Duration::from_secs(5), rx)
            .await
            .expect("rewind")
            .expect("reply");
        assert_eq!(report.message, "rewound");
        let after_transcript = handle.changes();
        assert_eq!(after_transcript.files.len(), 2, "{after_transcript:?}");
        let ledger = handle.changes_ledger().expect("ledger");
        ledger
            .apply_rewind(&[
                RewindRestore::Confirmed {
                    path: cwd.join("a.txt"),
                    bytes: Some(b"base\n".to_vec()),
                },
                RewindRestore::Unconfirmed {
                    path: cwd.join("b.txt"),
                },
                RewindRestore::Confirmed {
                    path: cwd.join("never.txt"),
                    bytes: Some(b"new\n".to_vec()),
                },
            ])
            .await;
        let snap = settled(&ledger).await;
        assert!(
            snap.files.iter().all(|file| file.path != "a.txt"),
            "{snap:?}"
        );
        assert_eq!(file(&snap, "b.txt").status, FileChangeStatus::Unknown);
        assert!(
            snap.files.iter().all(|file| file.path != "never.txt"),
            "{snap:?}"
        );
        std::fs::write(cwd.join("a.txt"), "base\n").unwrap();
        assert!(
            commit(
                &ledger,
                &cwd,
                "a.txt",
                "end\n",
                call("parent", "9", "later"),
            )
            .await
        );
        let later = settled(&ledger).await;
        let row = file(&later, "a.txt");
        assert_eq!(row.status, FileChangeStatus::Modified);
        assert_eq!(row.additions, Some(1));
        assert_eq!(row.deletions, Some(1));
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_changes_headless_continues_same_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let handle = open_new(
            &cwd,
            vec![
                write_script("note.txt", "one\ntwo\n", "c1"),
                bash_background_script("sleep 30", "c2"),
                text_script("wrote"),
            ],
        )
        .await;
        let mut events = handle.subscribe().expect("events");
        assert!(matches!(
            prompt(&handle, "p1", "write").await,
            TurnOutcome::Completed { .. }
        ));
        let running = handle.running_tasks();
        assert!(
            running.iter().any(|task| task.command == "sleep 30"),
            "background command must stay running without an extra poll: {running:?}"
        );
        let first = ready_changes(&handle).await;
        assert_eq!(first.totals(), Some((2, 0)));
        while let Ok(event) = events.try_recv() {
            let rendered = format!("{event:?}");
            assert!(
                !rendered.contains("Changes "),
                "headless session events must not carry rail text: {rendered}"
            );
        }
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(handle);
        let resumed = open_resume(
            &cwd,
            vec![
                write_script("note.txt", "one\n", "c2"),
                text_script("again"),
            ],
        )
        .await;
        let outcome = prompt(&resumed, "p2", "edit @note.txt").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let next = ready_changes(&resumed).await;
        assert_eq!(file(&next, "note.txt").status, FileChangeStatus::Added);
        assert_eq!(file(&next, "note.txt").additions, Some(1));
        assert_eq!(next.totals(), Some((1, 0)));
        resumed.shutdown().await.unwrap();
    }

    fn disk_paths(session: &Path) -> Vec<String> {
        let bytes = chat::read_changes_bytes(session).unwrap().expect("sidecar");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|file| file["path"].as_str().map(str::to_string))
            .collect()
    }

    #[tokio::test]
    async fn session_changes_delete_while_diff_computes_leaves_no_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let handle = open_new(&cwd, Vec::new()).await;
        let ledger = handle.changes_ledger().expect("ledger");
        ledger.hold_diffs_for_test(true);
        assert!(
            commit(
                &ledger,
                &cwd,
                "note.txt",
                "a\nb\n",
                call("parent", "t1", "c1"),
            )
            .await
        );
        let started = tokio::time::Instant::now();
        while !ledger.diff_computing() {
            if started.elapsed() > Duration::from_secs(5) {
                panic!("diff did not start computing");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let sidecar = chat::changes_path_for(&handle.session_path());
        assert!(
            sidecar.exists(),
            "confirmed version is durable before delete"
        );

        let release = Arc::clone(&ledger);
        let releaser = tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            while !release.persists_closed() {
                if started.elapsed() > Duration::from_secs(5) {
                    panic!("delete did not stop persists");
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            release.hold_diffs_for_test(false);
        });
        timeout(Duration::from_secs(5), handle.delete())
            .await
            .expect("delete timed out")
            .expect("delete reply");
        releaser.await.expect("releaser");
        let settle = tokio::time::Instant::now();
        while settle.elapsed() < Duration::from_millis(200) {
            assert!(
                !sidecar.exists(),
                "in-flight diff recreated the changes sidecar after delete"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn session_changes_failed_save_stays_unsaved_until_that_op_commits() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        ledger.wait_saves().await;
        assert!(ledger.snapshot().durable, "empty ledger should be durable");

        // Pending save succeeds; the confirm of a.txt fails once.
        chat::persist_fault::fail_atomic_replace_after(chat::changes_path_for(&session), 1);
        assert!(commit(&ledger, &cwd, "a.txt", "A\n", call("parent", "t1", "a")).await);
        settled(&ledger).await;
        ledger.wait_saves().await;
        assert!(
            !ledger.snapshot().durable,
            "failed confirm must stay not saved after its own diff save"
        );

        assert!(commit(&ledger, &cwd, "b.txt", "B\n", call("parent", "t1", "b")).await);
        settled(&ledger).await;
        ledger.wait_saves().await;
        let snap = ledger.snapshot();
        assert!(
            !snap.durable,
            "a later save of another path cleared the failed save: {snap:?}"
        );
        assert!(
            snap.files.iter().any(|file| file.path == "a.txt"),
            "{snap:?}"
        );
        assert!(
            snap.files.iter().any(|file| file.path == "b.txt"),
            "{snap:?}"
        );
        let stored = disk_paths(&session);
        assert!(
            !stored.iter().any(|path| path == "a.txt"),
            "failed path landed on disk: {stored:?}"
        );
        assert!(stored.iter().any(|path| path == "b.txt"), "{stored:?}");

        ledger
            .save_now(super::PersistOp::Confirm {
                path: "a.txt".into(),
                executor: Some("parent".into()),
                turn: Some("t1".into()),
                call: Some("a".into()),
                before: super::RawSnap::Absent,
                after: super::RawSnap::Bytes(b"A\n".to_vec()),
                write_ok: true,
            })
            .await;
        ledger.wait_saves().await;
        assert!(
            ledger.snapshot().durable,
            "committing the failed operation should clear the flag"
        );
        let stored = disk_paths(&session);
        assert!(stored.iter().any(|path| path == "a.txt"), "{stored:?}");
        assert!(stored.iter().any(|path| path == "b.txt"), "{stored:?}");
    }

    #[tokio::test]
    async fn session_changes_failed_first_confirm_never_rebases_after_resume() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        std::fs::write(cwd.join("note.txt"), "origin\n").unwrap();
        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;

        chat::persist_fault::fail_atomic_replace_after(chat::changes_path_for(&session), 1);
        assert!(
            commit(
                &ledger,
                &cwd,
                "note.txt",
                "origin\nfirst\n",
                call("parent", "1", "c1")
            )
            .await
        );
        until_saved(&ledger, "note.txt", Some(1), false).await;
        assert!(
            commit(
                &ledger,
                &cwd,
                "note.txt",
                "origin\nfirst\nsecond\n",
                call("parent", "2", "c2")
            )
            .await
        );
        until_saved(&ledger, "note.txt", Some(2), false).await;
        drop(ledger);

        let resumed =
            ChangesLedger::open_resume("parent".into(), cwd.clone(), session.clone()).await;
        assert_eq!(
            file(&settled(&resumed).await, "note.txt").status,
            FileChangeStatus::Unknown
        );
        assert!(
            commit(
                &resumed,
                &cwd,
                "note.txt",
                "origin\nfirst\nsecond\nthird\n",
                call("parent", "3", "c3")
            )
            .await
        );
        let continued = settled(&resumed).await;
        assert_eq!(
            file(&continued, "note.txt").status,
            FileChangeStatus::Unknown,
            "an unconfirmed first write must not rebase onto the next before image: {continued:?}"
        );
        assert_eq!(continued.totals(), None);

        // The second write's before image is not a trustworthy zero baseline.
        assert!(
            commit(
                &resumed,
                &cwd,
                "note.txt",
                "origin\nfirst\n",
                call("parent", "4", "c4")
            )
            .await
        );
        assert_eq!(
            file(&settled(&resumed).await, "note.txt").status,
            FileChangeStatus::Unknown
        );
        resumed.wait_saves().await;
        drop(resumed);
        let reopened = ChangesLedger::open_resume("parent".into(), cwd, session).await;
        let again = settled(&reopened).await;
        assert_eq!(file(&again, "note.txt").status, FileChangeStatus::Unknown);
        assert_eq!(again.totals(), None);
    }

    #[tokio::test]
    async fn session_changes_resume_pending_chain_stays_unknown_until_known_zero() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        std::fs::write(cwd.join("note.txt"), "original\n").unwrap();
        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        assert!(
            commit(
                &ledger,
                &cwd,
                "note.txt",
                "original\nfirst\n",
                call("parent", "1", "c1")
            )
            .await
        );
        until_saved(&ledger, "note.txt", Some(1), true).await;
        let ctx = context(&cwd, &ledger, &call("parent", "2", "pending"));
        assert!(ledger
            .before_write(&ctx, &cwd.join("note.txt"))
            .await
            .is_some());
        ledger.wait_saves().await;
        drop(ctx);
        drop(ledger);

        let resumed =
            ChangesLedger::open_resume("parent".into(), cwd.clone(), session.clone()).await;
        assert!(
            commit(
                &resumed,
                &cwd,
                "note.txt",
                "original\nfirst\nsecond\n",
                call("parent", "3", "c3")
            )
            .await
        );
        assert_eq!(
            file(&settled(&resumed).await, "note.txt").status,
            FileChangeStatus::Unknown
        );
        resumed.wait_saves().await;
        drop(resumed);

        let reopened =
            ChangesLedger::open_resume("parent".into(), cwd.clone(), session.clone()).await;
        assert_eq!(
            file(&settled(&reopened).await, "note.txt").status,
            FileChangeStatus::Unknown
        );
        assert!(
            commit(
                &reopened,
                &cwd,
                "note.txt",
                "original\n",
                call("parent", "4", "c4")
            )
            .await
        );
        assert!(
            settled(&reopened).await.files.is_empty(),
            "returning to the confirmed original baseline is still zero"
        );
        reopened.wait_saves().await;
        drop(reopened);
        let zero = ChangesLedger::open_resume("parent".into(), cwd, session).await;
        assert!(
            settled(&zero).await.files.is_empty(),
            "an older pending operation must not resurrect a confirmed zero"
        );
    }

    #[tokio::test]
    async fn session_changes_pending_rewind_zero_does_not_resurrect_after_resume() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        let path = cwd.join("note.txt");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        std::fs::write(&path, "original\n").unwrap();
        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        assert!(
            commit(
                &ledger,
                &cwd,
                "note.txt",
                "original\nfirst\n",
                call("parent", "1", "c1")
            )
            .await
        );
        until_saved(&ledger, "note.txt", Some(1), true).await;
        let ctx = context(&cwd, &ledger, &call("parent", "2", "pending"));
        assert!(ledger.before_write(&ctx, &path).await.is_some());
        ledger.wait_saves().await;
        drop(ctx);
        drop(ledger);

        let resumed =
            ChangesLedger::open_resume("parent".into(), cwd.clone(), session.clone()).await;
        assert_eq!(
            file(&settled(&resumed).await, "note.txt").status,
            FileChangeStatus::Unknown
        );
        std::fs::write(&path, "original\n").unwrap();
        resumed
            .apply_rewind(&[RewindRestore::Confirmed {
                path,
                bytes: Some(b"original\n".to_vec()),
            }])
            .await;
        resumed.wait_saves().await;
        assert!(settled(&resumed).await.files.is_empty());
        drop(resumed);

        let reopened = ChangesLedger::open_resume("parent".into(), cwd.clone(), session).await;
        assert!(
            settled(&reopened).await.files.is_empty(),
            "a confirmed rewind must supersede the older pending write"
        );
        assert!(
            commit(
                &reopened,
                &cwd,
                "note.txt",
                "original\nnext\n",
                call("parent", "3", "c3")
            )
            .await
        );
        assert_eq!(
            file(&settled(&reopened).await, "note.txt").status,
            FileChangeStatus::Unknown,
            "rewind must not repair an unconfirmed chain into an intact one"
        );
        reopened.wait_saves().await;
    }

    #[tokio::test]
    async fn session_changes_diff_enqueued_after_empty_queue_replaces_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ChangesLedger::new("parent-gap".into(), dir.path().to_path_buf());
        ledger.arm_empty_queue_gap();
        ledger.work.notify_waiters();
        timeout(Duration::from_secs(5), ledger.wait_empty_queue_gap())
            .await
            .expect("worker did not park with Notified held before the empty check");

        assert!(
            commit(
                &ledger,
                dir.path(),
                "gap.txt",
                "A\n",
                call("parent-gap", "t1", "c1"),
            )
            .await
        );
        let waiting = ledger.snapshot();
        assert_eq!(file(&waiting, "gap.txt").status, FileChangeStatus::Unknown);
        assert_eq!(file(&waiting, "gap.txt").additions, None);

        ledger.release_empty_queue_gap();
        let snap = settled(&ledger).await;
        let row = file(&snap, "gap.txt");
        assert_eq!(row.status, FileChangeStatus::Added);
        assert_eq!(row.additions, Some(1));
        assert_eq!(row.deletions, Some(0));
    }

    #[tokio::test]
    async fn session_changes_successful_confirm_and_newer_diff_clear_related_failures() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        ledger.wait_saves().await;
        assert!(ledger.snapshot().durable, "empty ledger should be durable");
        let changes = chat::changes_path_for(&session);

        ledger.hold_diffs_for_test(true);
        chat::persist_fault::fail_atomic_replace_for(changes.clone());
        let origin = call("parent", "t1", "a");
        let ctx = context(&cwd, &ledger, &origin);
        let path = cwd.join("a.txt");
        let token = ledger.before_write(&ctx, &path).await.expect("token");
        assert!(
            !ledger.snapshot().durable,
            "failed pending must stay not saved"
        );
        std::fs::write(&path, "A\n").unwrap();
        ledger.after_write(&ctx, token, true).await;
        let started = tokio::time::Instant::now();
        while !ledger.diff_computing() {
            if started.elapsed() > Duration::from_secs(5) {
                panic!("diff did not start computing");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let held = ledger.snapshot();
        assert!(
            held.durable,
            "successful confirm must clear the failed pending of the same write"
        );
        assert_eq!(file(&held, "a.txt").additions, None, "{held:?}");

        chat::persist_fault::fail_atomic_replace_for(changes.clone());
        ledger.hold_diffs_for_test(false);
        let failed_diff = until_saved(&ledger, "a.txt", Some(1), false).await;
        assert_eq!(file(&failed_diff, "a.txt").additions, Some(1));

        ledger
            .save_now(super::PersistOp::Diff {
                path: "a.txt".into(),
                version: 2,
                added: 9,
                removed: 9,
            })
            .await;
        ledger.wait_saves().await;
        let stale = ledger.snapshot();
        assert_eq!(file(&stale, "a.txt").additions, Some(1), "{stale:?}");
        assert!(
            !stale.durable,
            "a diff commit apply_diff rejected must not clear the failure"
        );

        assert!(commit(&ledger, &cwd, "a.txt", "A\nB\n", call("parent", "t2", "a2"),).await);
        let newer = until_saved(&ledger, "a.txt", Some(2), true).await;
        assert_eq!(file(&newer, "a.txt").additions, Some(2));

        let other = call("parent", "t3", "b");
        let other_ctx = context(&cwd, &ledger, &other);
        let other_path = cwd.join("b.txt");
        let other_token = ledger
            .before_write(&other_ctx, &other_path)
            .await
            .expect("token");
        chat::persist_fault::fail_atomic_replace_for(changes);
        std::fs::write(&other_path, "B\n").unwrap();
        ledger.after_write(&other_ctx, other_token, true).await;
        settled(&ledger).await;
        ledger.wait_saves().await;
        assert!(
            !ledger.snapshot().durable,
            "failed confirm on b.txt must stay not saved"
        );

        assert!(
            commit(
                &ledger,
                &cwd,
                "a.txt",
                "A\nB\nC\n",
                call("parent", "t4", "a3"),
            )
            .await
        );
        let snap = until_saved(&ledger, "a.txt", Some(3), false).await;
        assert!(
            !snap.durable,
            "a later success on another path cleared the failed confirm: {snap:?}"
        );
        let stored = disk_paths(&session);
        assert!(
            !stored.iter().any(|path| path == "b.txt"),
            "failed confirm landed on disk: {stored:?}"
        );
        assert!(stored.iter().any(|path| path == "a.txt"), "{stored:?}");
    }

    #[tokio::test]
    async fn session_changes_superseded_confirm_or_rewind_clears_an_older_failed_diff() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        ledger.wait_saves().await;
        let changes = chat::changes_path_for(&session);
        let path = cwd.join("a.txt");

        ledger.hold_diffs_for_test(true);
        assert!(commit(&ledger, &cwd, "a.txt", "A\n", call("parent", "t1", "a")).await);
        wait_diff_computing(&ledger).await;
        chat::persist_fault::fail_atomic_replace_for(changes.clone());
        ledger.hold_diffs_for_test(false);
        let failed = until_saved(&ledger, "a.txt", Some(1), false).await;
        assert_eq!(file(&failed, "a.txt").additions, Some(1));
        assert_eq!(ledger.version_of("a.txt"), Some(1));

        // Same bytes do not bump the version, so this diff is still outstanding.
        let same_origin = call("parent", "t1", "a-same");
        let same_ctx = context(&cwd, &ledger, &same_origin);
        let same_token = ledger.before_write(&same_ctx, &path).await.expect("token");
        ledger.after_write(&same_ctx, same_token, true).await;
        ledger.wait_saves().await;
        let same = ledger.snapshot();
        assert_eq!(ledger.version_of("a.txt"), Some(1));
        assert!(
            !same.durable,
            "equal-version diff is still the stats save: {same:?}"
        );

        // Deleting back to the absent baseline bumps the version and queues no diff.
        let zero_origin = call("parent", "t2", "a-zero");
        let zero_ctx = context(&cwd, &ledger, &zero_origin);
        let zero_token = ledger.before_write(&zero_ctx, &path).await.expect("token");
        std::fs::remove_file(&path).unwrap();
        ledger.after_write(&zero_ctx, zero_token, true).await;
        ledger.wait_saves().await;
        let cleared = settled(&ledger).await;
        assert_eq!(ledger.version_of("a.txt"), Some(2));
        assert!(
            cleared.files.iter().all(|file| file.path != "a.txt"),
            "{cleared:?}"
        );
        assert!(
            cleared.durable,
            "zero-net confirm should clear the older failed diff: {cleared:?}"
        );

        ledger.hold_diffs_for_test(true);
        assert!(commit(&ledger, &cwd, "a.txt", "A\n", call("parent", "t3", "a2")).await);
        wait_diff_computing(&ledger).await;
        chat::persist_fault::fail_atomic_replace_for(changes.clone());
        ledger.hold_diffs_for_test(false);
        let failed_again = until_saved(&ledger, "a.txt", Some(1), false).await;
        assert_eq!(ledger.version_of("a.txt"), Some(3));
        assert!(!failed_again.durable, "{failed_again:?}");

        let other = call("parent", "t4", "b");
        let other_ctx = context(&cwd, &ledger, &other);
        let other_path = cwd.join("b.txt");
        let other_token = ledger
            .before_write(&other_ctx, &other_path)
            .await
            .expect("token");
        chat::persist_fault::fail_atomic_replace_for(changes);
        std::fs::write(&other_path, "B\n").unwrap();
        ledger.after_write(&other_ctx, other_token, true).await;
        settled(&ledger).await;
        ledger.wait_saves().await;
        assert!(
            !ledger.snapshot().durable,
            "failed confirm on b.txt must stay"
        );
        let stored = disk_paths(&session);
        assert!(
            !stored.iter().any(|item| item == "b.txt"),
            "failed confirm landed on disk: {stored:?}"
        );

        ledger
            .apply_rewind(&[RewindRestore::Confirmed {
                path: path.clone(),
                bytes: None,
            }])
            .await;
        settled(&ledger).await;
        ledger.wait_saves().await;
        let after_rewind = ledger.snapshot();
        assert_eq!(ledger.version_of("a.txt"), Some(4));
        assert!(
            after_rewind.files.iter().all(|file| file.path != "a.txt"),
            "{after_rewind:?}"
        );
        assert!(
            !after_rewind.durable,
            "rewind cleared another path's failed confirm: {after_rewind:?}"
        );

        ledger
            .save_now(super::PersistOp::Confirm {
                path: "b.txt".into(),
                executor: Some("parent".into()),
                turn: Some("t4".into()),
                call: Some("b".into()),
                before: super::RawSnap::Absent,
                after: super::RawSnap::Bytes(b"B\n".to_vec()),
                write_ok: true,
            })
            .await;
        ledger.wait_saves().await;
        let saved = ledger.snapshot();
        assert!(
            saved.durable,
            "older failed diff survived rewind to baseline: {saved:?}"
        );
        let stored = disk_paths(&session);
        assert!(stored.iter().any(|item| item == "b.txt"), "{stored:?}");
        assert!(
            saved.files.iter().any(|file| file.path == "b.txt"),
            "{saved:?}"
        );
    }

    #[tokio::test]
    async fn session_changes_held_diff_replace_after_supersede_does_not_stick() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        ledger.wait_saves().await;
        let changes = chat::changes_path_for(&session);
        let path = cwd.join("a.txt");

        ledger.hold_diffs_for_test(true);
        assert!(commit(&ledger, &cwd, "a.txt", "A\n", call("parent", "t1", "a")).await);
        wait_diff_computing(&ledger).await;
        assert_eq!(ledger.version_of("a.txt"), Some(1));

        // Version moves on while the popped diff is still held, and that
        // confirm commits before the old replace runs.
        let zero_origin = call("parent", "t2", "a-zero");
        let zero_ctx = context(&cwd, &ledger, &zero_origin);
        let zero_token = ledger.before_write(&zero_ctx, &path).await.expect("token");
        std::fs::remove_file(&path).unwrap();
        ledger.after_write(&zero_ctx, zero_token, true).await;
        ledger.wait_saves().await;
        assert_eq!(ledger.version_of("a.txt"), Some(2));
        let hidden = ledger.snapshot();
        assert!(
            hidden.files.iter().all(|file| file.path != "a.txt"),
            "{hidden:?}"
        );
        assert!(
            hidden.durable,
            "zero-net confirm should be saved: {hidden:?}"
        );

        chat::persist_fault::fail_atomic_replace_for(changes.clone());
        ledger.hold_diffs_for_test(false);
        let started = tokio::time::Instant::now();
        while !ledger.persist_idle() {
            if started.elapsed() > Duration::from_secs(5) {
                panic!("held diff save did not finish");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let snap = ledger.snapshot();
        assert!(
            snap.durable,
            "superseded diff replace stuck Changes not saved: {snap:?}"
        );
        assert_eq!(ledger.version_of("a.txt"), Some(2));
        assert!(
            snap.files.iter().all(|file| file.path != "a.txt"),
            "{snap:?}"
        );
        let bytes = chat::read_changes_bytes(&session)
            .unwrap()
            .expect("sidecar");
        let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let disk_version = stored["files"].as_array().unwrap().iter().find_map(|file| {
            if file["path"].as_str() == Some("a.txt") {
                file["version"].as_u64()
            } else {
                None
            }
        });
        assert_eq!(
            disk_version,
            Some(2),
            "sidecar is not the superseded version"
        );
        let _ = chat::persist_fault::take_fail_atomic_replace(&changes);

        // The stats save for the current version must still stay failed.
        ledger.hold_diffs_for_test(true);
        assert!(commit(&ledger, &cwd, "b.txt", "B\n", call("parent", "t3", "b")).await);
        wait_diff_computing(&ledger).await;
        assert_eq!(ledger.version_of("b.txt"), Some(1));
        chat::persist_fault::fail_atomic_replace_for(changes);
        ledger.hold_diffs_for_test(false);
        let failed = until_saved(&ledger, "b.txt", Some(1), false).await;
        assert_eq!(ledger.version_of("b.txt"), Some(1));
        assert!(!failed.durable, "{failed:?}");

        ledger
            .save_now(super::PersistOp::Diff {
                path: "b.txt".into(),
                version: 1,
                added: 1,
                removed: 0,
            })
            .await;
        ledger.wait_saves().await;
        let saved = ledger.snapshot();
        assert!(
            saved.durable,
            "older superseded diff was recorded after its version moved on: {saved:?}"
        );
        assert_eq!(file(&saved, "b.txt").additions, Some(1));
    }

    #[tokio::test]
    async fn session_changes_empty_store_failure_recovers_after_successful_write() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        chat::persist_fault::fail_atomic_replace_for(chat::changes_path_for(&session));

        let ledger = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        ledger.wait_saves().await;
        assert!(!ledger.snapshot().durable, "initial empty save must fail");
        assert!(chat::read_changes_bytes(&session).unwrap().is_none());

        assert!(commit(&ledger, &cwd, "a.txt", "A\n", call("parent", "t1", "a")).await);
        settled(&ledger).await;
        ledger.wait_saves().await;
        let current = ledger.snapshot();
        assert_eq!(file(&current, "a.txt").additions, Some(1));

        let resumed = ChangesLedger::open_resume("parent".into(), cwd, session).await;
        settled(&resumed).await;
        resumed.wait_saves().await;
        let recovered = resumed.snapshot();
        assert!(recovered.durable, "subsequent write must be recoverable");
        assert_eq!(current.files, recovered.files);
        assert!(
            current.durable,
            "successful sidecar creation must clear the initial EnsureEmpty failure: {current:?}"
        );
    }

    #[tokio::test]
    async fn session_changes_concurrent_writers_do_not_lose_revision() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("parent.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let created = ChangesLedger::open_new("parent".into(), cwd.clone(), session.clone()).await;
        created.wait_saves().await;
        drop(created);
        let left = ChangesLedger::open_resume("parent".into(), cwd.clone(), session.clone()).await;
        let right = ChangesLedger::open_resume("parent".into(), cwd.clone(), session.clone()).await;
        let left_write = commit(&left, &cwd, "left.txt", "L\n", call("parent", "1", "left"));
        let right_write = commit(
            &right,
            &cwd,
            "right.txt",
            "R\n",
            call("parent", "1", "right"),
        );
        let (left_ok, right_ok) = tokio::join!(left_write, right_write);
        assert!(left_ok && right_ok);
        left.wait_saves().await;
        right.wait_saves().await;
        drop(left);
        drop(right);
        let resumed = ChangesLedger::open_resume("parent".into(), cwd.clone(), session).await;
        let snap = settled(&resumed).await;
        assert_eq!(file(&snap, "left.txt").status, FileChangeStatus::Added);
        assert_eq!(file(&snap, "right.txt").status, FileChangeStatus::Added);
        assert_eq!(snap.files.len(), 2, "{snap:?}");
    }

    #[tokio::test]
    async fn initialize_empty_changes_ledger_opens_resume_ready() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let session = cwd.join("forked.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();

        ChangesLedger::initialize_empty_store("forked".into(), cwd.clone(), session.clone())
            .await
            .expect("init empty changes store");
        let resumed = ChangesLedger::open_resume("forked".into(), cwd.clone(), session).await;
        let snap = settled(&resumed).await;
        assert!(
            matches!(snap.availability, ChangesAvailability::Ready),
            "{snap:?}"
        );
        assert!(snap.files.is_empty());
        assert!(
            commit(
                &resumed,
                &cwd,
                "new.txt",
                "hello\n",
                call("forked", "t1", "w1")
            )
            .await
        );
        let snap = settled(&resumed).await;
        assert_eq!(file(&snap, "new.txt").status, FileChangeStatus::Added);
    }
}
