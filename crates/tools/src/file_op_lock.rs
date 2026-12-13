//! Serializes concurrent mutating tool calls.
//!
//! Exclusive waiters stay ahead of later per-path grants so bash cannot start
//! while a write is only queued. Waiter Drop releases a grant even if the task
//! is aborted between oneshot send and guard construction.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use protocol::ExecutionOwner;

use crate::backends::{BackendAuthorityId, WriteReceipt};

pub fn file_paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WaitKind {
    SharedRead,
    SharedPath(String),
    WritePath(String),
    Exclusive,
}

impl WaitKind {
    fn conflicts_with(&self, other: &WaitKind) -> bool {
        match (self, other) {
            (WaitKind::Exclusive, _) | (_, WaitKind::Exclusive) => true,
            (WaitKind::SharedRead, WaitKind::SharedRead)
            | (WaitKind::SharedRead, WaitKind::SharedPath(_))
            | (WaitKind::SharedPath(_), WaitKind::SharedRead)
            | (WaitKind::SharedPath(_), WaitKind::SharedPath(_)) => false,
            (WaitKind::SharedRead, WaitKind::WritePath(_))
            | (WaitKind::WritePath(_), WaitKind::SharedRead) => true,
            (WaitKind::SharedPath(p1), WaitKind::WritePath(p2))
            | (WaitKind::WritePath(p1), WaitKind::SharedPath(p2))
            | (WaitKind::WritePath(p1), WaitKind::WritePath(p2)) => {
                file_paths_overlap(Path::new(p1), Path::new(p2))
            }
        }
    }
}

#[derive(Clone)]
pub struct FileOpLock {
    inner: Arc<Mutex<LockInner>>,
    next_id: Arc<AtomicU64>,
    mutation_epoch: Arc<AtomicU64>,
}

struct LockInner {
    active_global_readers: HashSet<u64>,
    active_path_readers: HashMap<u64, String>,
    active_writers: HashMap<u64, String>,
    exclusive_owner: Option<u64>,
    wait_queue: VecDeque<QueuedWaiter>,
    /// Task that holds each grant. Same-task reentry must not deadlock.
    holders: HashMap<u64, String>,
}

struct QueuedWaiter {
    id: u64,
    kind: WaitKind,
    tx: oneshot::Sender<()>,
    is_upgrade: bool,
}

struct WaiterTicket {
    manager: FileOpLock,
    id: u64,
    disarmed: bool,
}

impl Drop for WaiterTicket {
    fn drop(&mut self) {
        if !self.disarmed {
            self.manager.release_id(self.id);
        }
    }
}

impl FileOpLock {
    /// Key for a native file operation. Logical backends keep their own paths.
    pub fn native_path_key(path: &Path) -> std::path::PathBuf {
        crate::paths::native_file_path(path)
    }

    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LockInner {
                active_global_readers: HashSet::new(),
                active_path_readers: HashMap::new(),
                active_writers: HashMap::new(),
                exclusive_owner: None,
                wait_queue: VecDeque::new(),
                holders: HashMap::new(),
            })),
            next_id: Arc::new(AtomicU64::new(1)),
            mutation_epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn ptr_eq(left: &Self, right: &Self) -> bool {
        Arc::ptr_eq(&left.inner, &right.inner)
    }

    pub fn mutation_epoch(&self) -> u64 {
        self.mutation_epoch.load(Ordering::SeqCst)
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, LockInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn release_id(&self, id: u64) {
        let mut inner = self.lock_inner();
        inner.wait_queue.retain(|waiter| waiter.id != id);
        inner.active_global_readers.remove(&id);
        inner.active_path_readers.remove(&id);
        let mut mutated = inner.active_writers.remove(&id).is_some();
        if inner.exclusive_owner == Some(id) {
            inner.exclusive_owner = None;
            mutated = true;
        }
        inner.holders.remove(&id);
        if mutated {
            self.mutation_epoch.fetch_add(1, Ordering::SeqCst);
        }
        inner.process_queue();
    }

    fn current_task() -> Option<String> {
        tokio::task::try_id().map(|id| id.to_string())
    }

    fn held_by_current_task(&self, path: Option<&str>) -> bool {
        let Some(task) = Self::current_task() else {
            return false;
        };
        let inner = self.lock_inner();
        let held = |id: u64| inner.holders.get(&id).is_some_and(|holder| holder == &task);
        if inner.exclusive_owner.is_some_and(held) {
            return true;
        }
        match path {
            Some(path) => inner
                .active_writers
                .iter()
                .any(|(&id, active_path)| Path::new(path).starts_with(active_path) && held(id)),
            None => false,
        }
    }

    fn remember_holder(&self, id: u64) {
        let Some(task) = Self::current_task() else {
            return;
        };
        self.lock_inner().holders.insert(id, task);
    }

    fn guard(&self, id: u64, release: bool) -> FileOpLockGuard {
        if release {
            self.remember_holder(id);
        }
        FileOpLockGuard {
            manager: self.clone(),
            id,
            release,
        }
    }

    fn reserve_kind(&self, kind: WaitKind) -> PendingFileOpLock {
        let id = self.alloc_id();
        let mut inner = self.lock_inner();
        let blocked = inner.conflicts_with_active(&kind)
            || inner
                .wait_queue
                .iter()
                .any(|w| w.kind.conflicts_with(&kind));
        if blocked {
            let (tx, rx) = oneshot::channel();
            inner.wait_queue.push_back(QueuedWaiter {
                id,
                kind,
                tx,
                is_upgrade: false,
            });
            PendingFileOpLock {
                manager: self.clone(),
                id,
                state: PendingState::Queued {
                    ticket: WaiterTicket {
                        manager: self.clone(),
                        id,
                        disarmed: false,
                    },
                    rx,
                },
            }
        } else {
            inner.activate(id, &kind);
            PendingFileOpLock {
                manager: self.clone(),
                id,
                state: PendingState::Ready(Some(FileOpLockGuard {
                    manager: self.clone(),
                    id,
                    release: true,
                })),
            }
        }
    }

    pub fn reserve_shared_read(&self) -> PendingFileOpLock {
        self.reserve_kind(WaitKind::SharedRead)
    }

    pub fn reserve_shared_path(&self, path: &str) -> PendingFileOpLock {
        self.reserve_kind(WaitKind::SharedPath(path.to_string()))
    }

    pub fn reserve_write_path(&self, path: &str) -> PendingFileOpLock {
        self.reserve_kind(WaitKind::WritePath(path.to_string()))
    }

    pub fn reserve_exclusive(&self) -> PendingFileOpLock {
        self.reserve_kind(WaitKind::Exclusive)
    }

    pub async fn wait_for_shared_read(&self) -> FileOpLockGuard {
        if self.held_by_current_task(None) {
            return self.guard(0, false);
        }
        self.reserve_shared_read().wait().await
    }

    pub async fn wait_for_shared_path(&self, path: &str) -> FileOpLockGuard {
        if self.held_by_current_task(Some(path)) {
            return self.guard(0, false);
        }
        self.reserve_shared_path(path).wait().await
    }

    /// Acquire a per-path lock. Blocks if an exclusive lock is active, the same
    /// path is already locked, or an exclusive waiter is ahead in the queue.
    pub async fn wait_for_path(&self, path: &str) -> FileOpLockGuard {
        if self.held_by_current_task(Some(path)) {
            return self.guard(0, false);
        }
        self.reserve_write_path(path).wait().await
    }

    /// Acquire an exclusive lock. Blocks until all per-path locks are released
    /// and no other exclusive lock is active.
    pub async fn wait_for_exclusive(&self) -> FileOpLockGuard {
        if self.held_by_current_task(None) && self.lock_inner().exclusive_owner.is_some() {
            return self.guard(0, false);
        }
        self.reserve_exclusive().wait().await
    }
}

impl Default for FileOpLock {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FileOpLockGuard {
    manager: FileOpLock,
    id: u64,
    release: bool,
}

impl FileOpLockGuard {
    /// Atomically trade this held lock for an exclusive reservation ahead of any
    /// non-upgrade waiters already queued, preserving batch execution order.
    pub fn upgrade_to_exclusive(mut self) -> PendingFileOpLock {
        if !self.release {
            if self.manager.held_by_current_task(None)
                && self.manager.lock_inner().exclusive_owner.is_some()
            {
                return PendingFileOpLock {
                    manager: self.manager.clone(),
                    id: 0,
                    state: PendingState::Ready(Some(FileOpLockGuard {
                        manager: self.manager.clone(),
                        id: 0,
                        release: false,
                    })),
                };
            }
            return self.manager.reserve_exclusive();
        }

        self.release = false;
        let new_id = self.manager.alloc_id();
        let mut inner = self.manager.lock_inner();
        inner.active_global_readers.remove(&self.id);
        inner.active_path_readers.remove(&self.id);
        let mut mutated = inner.active_writers.remove(&self.id).is_some();
        if inner.exclusive_owner == Some(self.id) {
            inner.exclusive_owner = None;
            mutated = true;
        }
        inner.holders.remove(&self.id);
        if mutated {
            self.manager.mutation_epoch.fetch_add(1, Ordering::SeqCst);
        }

        let pos = inner
            .wait_queue
            .iter()
            .position(|w| !w.is_upgrade)
            .unwrap_or(inner.wait_queue.len());
        if pos == 0 && !inner.conflicts_with_active(&WaitKind::Exclusive) {
            inner.activate(new_id, &WaitKind::Exclusive);
            PendingFileOpLock {
                manager: self.manager.clone(),
                id: new_id,
                state: PendingState::Ready(Some(FileOpLockGuard {
                    manager: self.manager.clone(),
                    id: new_id,
                    release: true,
                })),
            }
        } else {
            let (tx, rx) = oneshot::channel();
            inner.wait_queue.insert(
                pos,
                QueuedWaiter {
                    id: new_id,
                    kind: WaitKind::Exclusive,
                    tx,
                    is_upgrade: true,
                },
            );
            inner.process_queue();
            PendingFileOpLock {
                manager: self.manager.clone(),
                id: new_id,
                state: PendingState::Queued {
                    ticket: WaiterTicket {
                        manager: self.manager.clone(),
                        id: new_id,
                        disarmed: false,
                    },
                    rx,
                },
            }
        }
    }
}

impl Drop for FileOpLockGuard {
    fn drop(&mut self) {
        if self.release {
            self.manager.release_id(self.id);
        }
    }
}

pub struct PendingFileOpLock {
    manager: FileOpLock,
    id: u64,
    state: PendingState,
}

enum PendingState {
    Ready(Option<FileOpLockGuard>),
    Queued {
        ticket: WaiterTicket,
        rx: oneshot::Receiver<()>,
    },
}

impl PendingFileOpLock {
    pub async fn wait(mut self) -> FileOpLockGuard {
        match &mut self.state {
            PendingState::Ready(guard) => {
                let guard = guard.take().expect("ready guard present");
                if guard.release {
                    self.manager.remember_holder(self.id);
                }
                guard
            }
            PendingState::Queued { ticket, rx } => {
                if rx.await.is_err() {
                    unreachable!("PendingFileOpLock waiter dropped before activation");
                }
                ticket.disarmed = true;
                self.manager.remember_holder(self.id);
                FileOpLockGuard {
                    manager: self.manager.clone(),
                    id: self.id,
                    release: true,
                }
            }
        }
    }

    pub fn releaser(&self) -> FileOpLockReleaser {
        FileOpLockReleaser {
            inner: Arc::clone(&self.manager.inner),
            id: self.id,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.state, PendingState::Ready(_))
    }
}

#[derive(Clone)]
pub struct FileOpLockReleaser {
    inner: Arc<Mutex<LockInner>>,
    id: u64,
}

impl FileOpLockReleaser {
    pub fn release_if_active(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed_global_reader = inner.active_global_readers.remove(&self.id);
        let removed_reader = inner.active_path_readers.remove(&self.id).is_some();
        let removed_writer = inner.active_writers.remove(&self.id).is_some();
        let removed_exclusive = if inner.exclusive_owner == Some(self.id) {
            inner.exclusive_owner = None;
            true
        } else {
            false
        };
        if removed_global_reader || removed_reader || removed_writer || removed_exclusive {
            inner.holders.remove(&self.id);
            inner.process_queue();
        }
    }
}

impl LockInner {
    fn activate(&mut self, id: u64, kind: &WaitKind) {
        match kind {
            WaitKind::SharedRead => {
                self.active_global_readers.insert(id);
            }
            WaitKind::SharedPath(path) => {
                self.active_path_readers.insert(id, path.clone());
            }
            WaitKind::WritePath(path) => {
                self.active_writers.insert(id, path.clone());
            }
            WaitKind::Exclusive => {
                self.exclusive_owner = Some(id);
            }
        }
    }

    fn deactivate(&mut self, id: u64, kind: &WaitKind) {
        match kind {
            WaitKind::SharedRead => {
                self.active_global_readers.remove(&id);
            }
            WaitKind::SharedPath(_) => {
                self.active_path_readers.remove(&id);
            }
            WaitKind::WritePath(_) => {
                self.active_writers.remove(&id);
            }
            WaitKind::Exclusive => {
                if self.exclusive_owner == Some(id) {
                    self.exclusive_owner = None;
                }
            }
        }
    }

    fn conflicts_with_active(&self, kind: &WaitKind) -> bool {
        if self.exclusive_owner.is_some() {
            return true;
        }
        match kind {
            WaitKind::Exclusive => {
                !self.active_global_readers.is_empty()
                    || !self.active_path_readers.is_empty()
                    || !self.active_writers.is_empty()
            }
            WaitKind::WritePath(p) => {
                !self.active_global_readers.is_empty()
                    || self
                        .active_writers
                        .values()
                        .any(|w| file_paths_overlap(Path::new(w), Path::new(p)))
                    || self
                        .active_path_readers
                        .values()
                        .any(|r| file_paths_overlap(Path::new(r), Path::new(p)))
            }
            WaitKind::SharedPath(p) => self
                .active_writers
                .values()
                .any(|w| file_paths_overlap(Path::new(w), Path::new(p))),
            WaitKind::SharedRead => !self.active_writers.is_empty(),
        }
    }

    fn process_queue(&mut self) {
        let mut i = 0;
        while i < self.wait_queue.len() {
            if self.exclusive_owner.is_some() {
                break;
            }
            let cand_kind = &self.wait_queue[i].kind;
            let blocked = self.conflicts_with_active(cand_kind)
                || self
                    .wait_queue
                    .range(..i)
                    .any(|ahead| ahead.kind.conflicts_with(cand_kind));
            if blocked {
                if matches!(cand_kind, WaitKind::Exclusive) {
                    break;
                }
                i += 1;
                continue;
            }
            let waiter = self.wait_queue.remove(i).expect("index in bounds");
            self.activate(waiter.id, &waiter.kind);
            if waiter.tx.send(()).is_err() {
                // Defensive only: unreachable under current invariants
                // (WaiterTicket::drop removes the waiter under this mutex first).
                self.deactivate(waiter.id, &waiter.kind);
                i = 0;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackedPhase {
    Preflight,
    PotentiallySent,
    Unknown,
}

#[derive(Clone, Copy)]
enum QuarantineKind {
    Legacy,
    Tracked { ticket: u64, phase: TrackedPhase },
}

/// Pins an open descriptor to a regular local file so recycled inodes cannot
/// alias a deleted quarantined file.
#[derive(Clone)]
pub struct LocalFilePin {
    device: u64,
    inode: u64,
    #[cfg(unix)]
    file: Option<Arc<std::fs::File>>,
}

impl LocalFilePin {
    pub fn device(&self) -> u64 {
        self.device
    }

    pub fn inode(&self) -> u64 {
        self.inode
    }

    pub fn same_file(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }

    #[cfg(unix)]
    pub fn capture(path: &Path) -> std::io::Result<Option<Self>> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if !meta.file_type().is_file() {
            return Ok(Some(Self {
                device: meta.dev(),
                inode: meta.ino(),
                file: None,
            }));
        }
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => {
                let opened_meta = file.metadata()?;
                if opened_meta.file_type().is_file() {
                    Ok(Some(Self {
                        device: opened_meta.dev(),
                        inode: opened_meta.ino(),
                        file: Some(Arc::new(file)),
                    }))
                } else {
                    Ok(Some(Self {
                        device: opened_meta.dev(),
                        inode: opened_meta.ino(),
                        file: None,
                    }))
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ) =>
            {
                Ok(Some(Self {
                    device: meta.dev(),
                    inode: meta.ino(),
                    file: None,
                }))
            }
            Err(err) => Err(err),
        }
    }

    #[cfg(not(unix))]
    pub fn capture(_path: &Path) -> std::io::Result<Option<Self>> {
        Ok(None)
    }

    #[cfg(unix)]
    fn is_unlinked(&self) -> bool {
        use std::os::unix::fs::MetadataExt;

        self.file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .is_some_and(|meta| meta.nlink() == 0)
    }

    #[cfg(not(unix))]
    fn is_unlinked(&self) -> bool {
        false
    }
}

struct QuarantineEntry {
    operation_id: String,
    kind: QuarantineKind,
    local_file_pin: Option<LocalFilePin>,
}

impl QuarantineEntry {
    fn is_evictable_unlinked_local_file(&self) -> bool {
        // Only evict settled-unknown or legacy entries; active preflight/sent
        // admissions must remain intact so TrackedWorkspaceWrite::confirm can find them.
        matches!(
            self.kind,
            QuarantineKind::Legacy
                | QuarantineKind::Tracked {
                    phase: TrackedPhase::Unknown,
                    ..
                }
        ) && self
            .local_file_pin
            .as_ref()
            .is_some_and(LocalFilePin::is_unlinked)
    }
}

// Local file IDs have their own variant and can never collide with an
// authority/path string, even if a backend chooses the same textual value.
#[derive(Clone, Hash, PartialEq, Eq)]
enum QuarantineKey {
    Path(String, String),
    LocalFile {
        authority: String,
        device: u64,
        inode: u64,
    },
}
type QuarantineMap = HashMap<QuarantineKey, Vec<QuarantineEntry>>;

fn prune_unlinked_local_files(quarantine: &mut QuarantineMap) {
    quarantine.retain(|key, entries| {
        if !matches!(key, QuarantineKey::LocalFile { .. }) {
            return true;
        }
        entries.retain(|entry| !entry.is_evictable_unlinked_local_file());
        !entries.is_empty()
    });
}

/// Owns a single local write admission until its receipt is confirmed.
/// Dropping before the send releases the admission; dropping after the send
/// preserves an unknown obligation. This does not retain the remote request.
pub struct TrackedWorkspaceWrite {
    quarantine: Arc<Mutex<QuarantineMap>>,
    key: QuarantineKey,
    ticket: u64,
    sent: bool,
    settled: bool,
}

impl TrackedWorkspaceWrite {
    /// Switch to potentially-sent before polling the side-effecting request.
    pub fn mark_sent(&mut self) -> bool {
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = quarantine.get_mut(&self.key).and_then(|entries| {
            entries.iter_mut().find(|entry| matches!(entry.kind,
                QuarantineKind::Tracked { ticket, phase: TrackedPhase::Preflight } if ticket == self.ticket))
        }) else { return false; };
        entry.kind = QuarantineKind::Tracked {
            ticket: self.ticket,
            phase: TrackedPhase::PotentiallySent,
        };
        self.sent = true;
        true
    }

    /// Only the original local ticket can settle a confirmed tracked write.
    pub fn confirm(mut self) -> bool {
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = remove_tracked(&mut quarantine, &self.key, self.ticket);
        self.settled = true;
        removed
    }
}

impl Drop for TrackedWorkspaceWrite {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.sent {
            remove_tracked(&mut quarantine, &self.key, self.ticket);
            return;
        }
        if let Some(entry) = quarantine.get_mut(&self.key).and_then(|entries| {
            entries.iter_mut().find(|entry| {
                matches!(entry.kind,
                QuarantineKind::Tracked { ticket, .. } if ticket == self.ticket)
            })
        }) {
            entry.kind = QuarantineKind::Tracked {
                ticket: self.ticket,
                phase: TrackedPhase::Unknown,
            };
        }
        if matches!(self.key, QuarantineKey::LocalFile { .. }) {
            prune_unlinked_local_files(&mut quarantine);
        }
    }
}

fn remove_tracked(quarantine: &mut QuarantineMap, key: &QuarantineKey, ticket: u64) -> bool {
    let Some(entries) = quarantine.get_mut(key) else {
        return false;
    };
    let Some(index) = entries.iter().position(|entry| {
        matches!(entry.kind,
        QuarantineKind::Tracked { ticket: current, .. } if current == ticket)
    }) else {
        return false;
    };
    entries.remove(index);
    if entries.is_empty() {
        quarantine.remove(key);
    }
    true
}

/// One path lock per file authority in this process, plus unconfirmed-write quarantine.
pub struct WorkspaceMutationCoordinator {
    locks: Mutex<HashMap<String, FileOpLock>>,
    quarantine: Arc<Mutex<QuarantineMap>>,
    next_tracked_ticket: AtomicU64,
}

impl WorkspaceMutationCoordinator {
    fn new() -> Self {
        Self {
            locks: Mutex::new(HashMap::new()),
            quarantine: Arc::new(Mutex::new(HashMap::new())),
            next_tracked_ticket: AtomicU64::new(1),
        }
    }

    pub fn lock_for(&self, authority: &BackendAuthorityId) -> FileOpLock {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.entry(authority.clone()).or_default().clone()
    }

    /// Atomically reserve a path before a remote write's revision preflight.
    /// Existing active and unknown operations both prevent another admission.
    pub fn try_begin_tracked_write(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
        _owner: &ExecutionOwner,
    ) -> Option<TrackedWorkspaceWrite> {
        self.try_begin_tracked_key(quarantine_key(authority, path), operation_id, None)
    }

    /// Reserve a verified local file identity independently of path spellings.
    pub fn try_begin_tracked_local_file(
        &self,
        authority: &BackendAuthorityId,
        device: u64,
        inode: u64,
        operation_id: &str,
        _owner: &ExecutionOwner,
    ) -> Option<TrackedWorkspaceWrite> {
        self.try_begin_tracked_key(local_file_key(authority, device, inode), operation_id, None)
    }

    /// Reserve a local file identity pinned to an open descriptor so unlinked
    /// inodes can be evicted before the OS reuses them.
    pub fn try_begin_tracked_local_file_pinned(
        &self,
        authority: &BackendAuthorityId,
        pin: &LocalFilePin,
        operation_id: &str,
        _owner: &ExecutionOwner,
    ) -> Option<TrackedWorkspaceWrite> {
        self.try_begin_tracked_key(
            local_file_key(authority, pin.device(), pin.inode()),
            operation_id,
            Some(pin.clone()),
        )
    }

    fn try_begin_tracked_key(
        &self,
        key: QuarantineKey,
        operation_id: &str,
        local_file_pin: Option<LocalFilePin>,
    ) -> Option<TrackedWorkspaceWrite> {
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(key, QuarantineKey::LocalFile { .. }) {
            prune_unlinked_local_files(&mut quarantine);
        }
        if quarantine.contains_key(&key) {
            return None;
        }
        let ticket = self
            .next_tracked_ticket
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .ok()?;
        quarantine.insert(
            key.clone(),
            vec![QuarantineEntry {
                operation_id: operation_id.to_string(),
                kind: QuarantineKind::Tracked {
                    ticket,
                    phase: TrackedPhase::Preflight,
                },
                local_file_pin,
            }],
        );
        Some(TrackedWorkspaceWrite {
            quarantine: Arc::clone(&self.quarantine),
            key,
            ticket,
            sent: false,
            settled: false,
        })
    }

    pub fn note_unconfirmed(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
        _owner: &ExecutionOwner,
    ) {
        self.note_unconfirmed_key(quarantine_key(authority, path), operation_id, None);
    }

    pub fn note_unconfirmed_local_file(
        &self,
        authority: &BackendAuthorityId,
        device: u64,
        inode: u64,
        operation_id: &str,
        _owner: &ExecutionOwner,
    ) {
        self.note_unconfirmed_key(local_file_key(authority, device, inode), operation_id, None);
    }

    pub fn note_unconfirmed_local_file_pinned(
        &self,
        authority: &BackendAuthorityId,
        pin: &LocalFilePin,
        operation_id: &str,
        _owner: &ExecutionOwner,
    ) {
        self.note_unconfirmed_key(
            local_file_key(authority, pin.device(), pin.inode()),
            operation_id,
            Some(pin.clone()),
        );
    }

    fn note_unconfirmed_key(
        &self,
        key: QuarantineKey,
        operation_id: &str,
        local_file_pin: Option<LocalFilePin>,
    ) {
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(key, QuarantineKey::LocalFile { .. }) {
            prune_unlinked_local_files(&mut quarantine);
        }
        quarantine.entry(key).or_default().push(QuarantineEntry {
            operation_id: operation_id.to_string(),
            kind: QuarantineKind::Legacy,
            local_file_pin,
        });
    }

    // A legacy string ID without an owner is proof for at most one legacy
    // obligation. Tracked obligations can only be settled by their ticket.
    fn clear_unique_legacy(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
    ) -> bool {
        if operation_id.is_empty() {
            return false;
        }
        let key = quarantine_key(authority, path);
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entries) = quarantine.get_mut(&key) else {
            return false;
        };
        let mut matching = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.operation_id == operation_id)
            .map(|(index, _)| index);
        let Some(index) = matching.next() else {
            return false;
        };
        if matching.next().is_some() || !matches!(entries[index].kind, QuarantineKind::Legacy) {
            return false;
        }
        entries.remove(index);
        if entries.is_empty() {
            quarantine.remove(&key);
        }
        true
    }

    /// An explicit receipt is proof the write finished. A different or
    /// ambiguous operation does not clear any outstanding obligation.
    pub fn clear_receipt(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        receipt: &WriteReceipt,
    ) -> bool {
        self.clear_unique_legacy(authority, path, &receipt.operation_id)
    }

    /// The server rejected the write. A timeout is not this proof.
    pub fn clear_rejected(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
    ) -> bool {
        self.clear_unique_legacy(authority, path, operation_id)
    }

    /// Cancelled while the caller's token is cancelled. A timeout is not this proof.
    pub fn clear_proved_stop(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
        cancel: &CancellationToken,
    ) -> bool {
        cancel.is_cancelled() && self.clear_unique_legacy(authority, path, operation_id)
    }

    pub fn note_reread(&self, _authority: &BackendAuthorityId, _path: &Path) {}

    pub fn note_timeout(&self, _authority: &BackendAuthorityId, _path: &Path) {}

    pub fn is_quarantined(&self, authority: &BackendAuthorityId, path: &Path) -> bool {
        self.quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&quarantine_key(authority, path))
    }

    pub fn is_local_file_quarantined(
        &self,
        authority: &BackendAuthorityId,
        device: u64,
        inode: u64,
    ) -> bool {
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_unlinked_local_files(&mut quarantine);
        quarantine.contains_key(&local_file_key(authority, device, inode))
    }
}

fn local_file_key(authority: &str, device: u64, inode: u64) -> QuarantineKey {
    QuarantineKey::LocalFile {
        authority: authority.to_string(),
        device,
        inode,
    }
}

fn quarantine_key(authority: &str, path: &Path) -> QuarantineKey {
    let logical = if authority.starts_with("mcp:") {
        protocol::workspace::normalize_lexically(path)
    } else {
        path.to_path_buf()
    };
    QuarantineKey::Path(
        authority.to_string(),
        logical.to_string_lossy().into_owned(),
    )
}

pub fn workspace_mutations() -> &'static WorkspaceMutationCoordinator {
    static COORDINATOR: OnceLock<WorkspaceMutationCoordinator> = OnceLock::new();
    COORDINATOR.get_or_init(WorkspaceMutationCoordinator::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex as TokioMutex;

    #[test]
    #[cfg(unix)]
    fn native_file_lock_keeps_the_leaf_and_resolves_parent_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/Foo.rs"), "old").unwrap();
        std::os::unix::fs::symlink("src", root.join("alias")).unwrap();
        std::os::unix::fs::symlink("Foo.rs", root.join("src/link")).unwrap();
        let key = |name: &str| FileOpLock::native_path_key(&root.join(name));
        assert_eq!(key("src/Foo.rs"), key("alias/Foo.rs"));
        assert_ne!(key("src/Foo.rs"), key("alias/link"));
        assert_eq!(
            key("src/Foo.rs") == key("alias/foo.rs"),
            root.join("src/foo.rs").try_exists().unwrap()
        );
    }

    #[test]
    fn local_file_identity_and_textual_path_are_distinct_domains() {
        let coordinator = WorkspaceMutationCoordinator::new();
        let authority = "client".to_string();
        let owner = ExecutionOwner {
            session_id: "identity-domain".into(),
            executor_id: None,
            turn_id: None,
        };
        let path = Path::new("/device/1/inode/2");
        let path_ticket = coordinator
            .try_begin_tracked_write(&authority, path, "path", &owner)
            .unwrap();
        let mut file_ticket = coordinator
            .try_begin_tracked_local_file(&authority, 1, 2, "file", &owner)
            .expect("a textual path must not collide with a typed local file identity");
        assert!(file_ticket.mark_sent());
        drop(file_ticket);
        drop(path_ticket);
        assert!(!coordinator.is_quarantined(&authority, path));
        assert!(coordinator.is_local_file_quarantined(&authority, 1, 2));
        assert!(!coordinator.is_local_file_quarantined(&authority, 1, 3));
    }

    #[test]
    fn local_file_receipt_does_not_clear_another_unknown() {
        let coordinator = WorkspaceMutationCoordinator::new();
        let authority = "client".to_string();
        let owner = ExecutionOwner {
            session_id: "identity-owner".into(),
            executor_id: None,
            turn_id: None,
        };
        let mut ticket = coordinator
            .try_begin_tracked_local_file(&authority, 11, 22, "same-id", &owner)
            .unwrap();
        assert!(ticket.mark_sent());
        coordinator.note_unconfirmed_local_file(&authority, 11, 22, "same-id", &owner);
        assert!(ticket.confirm());
        assert!(
            coordinator.is_local_file_quarantined(&authority, 11, 22),
            "settling this ticket must preserve an independent same-id obligation"
        );
    }

    #[tokio::test]
    async fn serializes_same_path() {
        let mgr = FileOpLock::new();
        let order = Arc::new(TokioMutex::new(Vec::new()));

        let guard1 = mgr.wait_for_path("a.ts").await;
        let order2 = order.clone();
        let mgr2 = mgr.clone();
        let handle = tokio::spawn(async move {
            order2.lock().await.push("2-waiting");
            let _guard2 = mgr2.wait_for_path("a.ts").await;
            order2.lock().await.push("2-acquired");
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        order.lock().await.push("1-releasing");
        drop(guard1);

        handle.await.unwrap();
        let log = order.lock().await;
        assert_eq!(log.as_slice(), &["2-waiting", "1-releasing", "2-acquired"]);
    }

    #[tokio::test]
    async fn allows_different_paths_concurrently() {
        let mgr = FileOpLock::new();
        let _guard_a = mgr.wait_for_path("a.ts").await;

        let mgr2 = mgr.clone();
        let handle = tokio::spawn(async move {
            let _guard_b = mgr2.wait_for_path("b.ts").await;
            true
        });

        let result = tokio::time::timeout(std::time::Duration::from_millis(100), handle)
            .await
            .expect("should not timeout")
            .expect("should not panic");
        assert!(result);
    }

    #[tokio::test]
    async fn exclusive_blocks_file_locks() {
        let mgr = FileOpLock::new();
        let exclusive = mgr.wait_for_exclusive().await;
        let acquired = Arc::new(std::sync::Mutex::new(false));

        let mgr2 = mgr.clone();
        let acquired2 = acquired.clone();
        let handle = tokio::spawn(async move {
            let _guard = mgr2.wait_for_path("a.ts").await;
            *acquired2.lock().expect("acquired") = true;
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!*acquired.lock().expect("acquired"));

        drop(exclusive);
        handle.await.unwrap();
        assert!(*acquired.lock().expect("acquired"));
    }

    #[tokio::test]
    async fn abort_queued_waiter_does_not_leak_lock() {
        let mgr = FileOpLock::new();
        let held = mgr.wait_for_path("a.ts").await;
        let waiter = {
            let mgr = mgr.clone();
            tokio::spawn(async move {
                let _guard = mgr.wait_for_path("a.ts").await;
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        waiter.abort();
        let _ = waiter.await;
        drop(held);
        let _next = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            mgr.wait_for_path("a.ts"),
        )
        .await
        .expect("aborted waiter must not leave a phantom path lock");
    }

    #[cfg(unix)]
    #[test]
    fn pinned_local_file_quarantine_evicts_after_last_link_removed_but_preserves_hardlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "hello").expect("write a");
        std::fs::hard_link(&a, &b).expect("hardlink b");

        let coordinator = WorkspaceMutationCoordinator::new();
        let authority = "client".to_string();
        let owner = ExecutionOwner {
            session_id: "pinned-evict".into(),
            executor_id: None,
            turn_id: None,
        };
        let pin = LocalFilePin::capture(&a)
            .expect("capture")
            .expect("some pin");
        let mut local_ticket = coordinator
            .try_begin_tracked_local_file_pinned(&authority, &pin, "op-local", &owner)
            .expect("begin pinned local file");
        assert!(local_ticket.mark_sent());
        drop(local_ticket);

        let mut path_ticket = coordinator
            .try_begin_tracked_write(&authority, &a, "op-path", &owner)
            .expect("begin path write");
        assert!(path_ticket.mark_sent());
        drop(path_ticket);

        assert!(coordinator.is_local_file_quarantined(&authority, pin.device(), pin.inode()));
        assert!(coordinator.is_quarantined(&authority, &a));

        // Removing one hardlink leaves nlink == 1: local file quarantine must stay.
        std::fs::remove_file(&a).expect("remove a");
        assert!(coordinator.is_local_file_quarantined(&authority, pin.device(), pin.inode()));

        // Removing the last link brings nlink == 0: local file quarantine evicts, path quarantine remains.
        std::fs::remove_file(&b).expect("remove b");
        assert!(!coordinator.is_local_file_quarantined(&authority, pin.device(), pin.inode()));
        assert!(coordinator.is_quarantined(&authority, &a));
    }

    #[cfg(unix)]
    #[test]
    fn active_pinned_local_file_admission_confirms_even_if_unlinked_in_flight() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("inflight.txt");
        std::fs::write(&path, "hello").expect("write inflight");

        let coordinator = WorkspaceMutationCoordinator::new();
        let authority = "client".to_string();
        let owner = ExecutionOwner {
            session_id: "pinned-inflight".into(),
            executor_id: None,
            turn_id: None,
        };
        let pin = LocalFilePin::capture(&path)
            .expect("capture")
            .expect("some pin");
        let mut ticket = coordinator
            .try_begin_tracked_local_file_pinned(&authority, &pin, "op-inflight", &owner)
            .expect("begin pinned local file");
        assert!(ticket.mark_sent());

        std::fs::remove_file(&path).expect("unlink inflight");
        assert!(
            coordinator.is_local_file_quarantined(&authority, pin.device(), pin.inode()),
            "in-flight PotentiallySent admission must not be evicted before confirm"
        );
        assert!(ticket.confirm());
        assert!(!coordinator.is_local_file_quarantined(&authority, pin.device(), pin.inode()));
    }

    #[tokio::test]
    async fn shared_reads_run_concurrently() {
        let mgr = FileOpLock::new();
        let p1 = mgr.reserve_shared_path("a.rs");
        let p2 = mgr.reserve_shared_path("a.rs");
        let p3 = mgr.reserve_shared_path("src");

        assert!(p1.is_ready());
        assert!(p2.is_ready());
        assert!(p3.is_ready());

        let g1 = p1.wait().await;
        let g2 = p2.wait().await;
        let g3 = p3.wait().await;

        let g4 = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            mgr.wait_for_shared_path("a.rs"),
        )
        .await
        .expect("wait_for_shared_path should acquire immediately while reads are held");

        drop((g1, g2, g3, g4));
    }

    #[tokio::test]
    async fn shared_read_waits_behind_queued_writer_for_same_path() {
        let mgr = FileOpLock::new();
        let g1 = mgr.wait_for_shared_path("a.rs").await;

        let p_writer = mgr.reserve_write_path("a.rs");
        assert!(!p_writer.is_ready());
        let p_reader2 = mgr.reserve_shared_path("a.rs");
        assert!(!p_reader2.is_ready());

        let order = Arc::new(std::sync::Mutex::new(Vec::new()));

        let order_w = order.clone();
        let h_writer = tokio::spawn(async move {
            let _g = p_writer.wait().await;
            order_w.lock().unwrap().push("writer");
        });

        let order_r = order.clone();
        let h_reader = tokio::spawn(async move {
            let _g = p_reader2.wait().await;
            order_r.lock().unwrap().push("reader2");
        });

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(g1);

        h_writer.await.unwrap();
        h_reader.await.unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["writer", "reader2"]);
    }

    #[tokio::test]
    async fn disjoint_shared_read_and_write_run_concurrently_and_bypass_blocked_writer() {
        let mgr = FileOpLock::new();
        let g_a = mgr.wait_for_path("a.rs").await;

        let p_blocked = mgr.reserve_write_path("a.rs");
        assert!(!p_blocked.is_ready());

        let p_read_b = mgr.reserve_shared_path("b.rs");
        let p_write_c = mgr.reserve_write_path("c.rs");

        assert!(p_read_b.is_ready());
        assert!(p_write_c.is_ready());

        let g_b = tokio::time::timeout(std::time::Duration::from_millis(50), p_read_b.wait())
            .await
            .expect("p_read_b acquires immediately");
        let g_c = tokio::time::timeout(std::time::Duration::from_millis(50), p_write_c.wait())
            .await
            .expect("p_write_c acquires immediately");

        drop((g_b, g_c));
        drop(g_a);

        let g_blocked =
            tokio::time::timeout(std::time::Duration::from_millis(50), p_blocked.wait())
                .await
                .expect("p_blocked acquires after g_a dropped");
        drop(g_blocked);
    }

    #[tokio::test]
    async fn directory_read_conflicts_with_nested_write_not_sibling_prefix() {
        let mgr = FileOpLock::new();
        let g_dir = mgr.wait_for_shared_path("/ws/src").await;

        let p_sibling = mgr.reserve_write_path("/ws/src2/main.rs");
        assert!(p_sibling.is_ready());
        let g_sibling =
            tokio::time::timeout(std::time::Duration::from_millis(50), p_sibling.wait())
                .await
                .expect("sibling acquires immediately");
        drop(g_sibling);

        let p_nested = mgr.reserve_write_path("/ws/src/main.rs");
        assert!(!p_nested.is_ready());

        let acquired_nested = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acquired_clone = acquired_nested.clone();
        let h_nested = tokio::spawn(async move {
            let _g = p_nested.wait().await;
            acquired_clone.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!acquired_nested.load(Ordering::SeqCst));

        drop(g_dir);
        h_nested.await.unwrap();
        assert!(acquired_nested.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn exclusive_acts_as_admission_barrier_around_reads_and_writes() {
        let mgr = FileOpLock::new();
        let g_a = mgr.wait_for_shared_path("a.rs").await;
        let g_b = mgr.wait_for_shared_path("b.rs").await;

        let p_excl = mgr.reserve_exclusive();
        assert!(!p_excl.is_ready());

        let p_after_read = mgr.reserve_shared_path("b.rs");
        let p_after_write = mgr.reserve_write_path("c.rs");
        assert!(!p_after_read.is_ready());
        assert!(!p_after_write.is_ready());

        let stages = Arc::new(std::sync::Mutex::new(Vec::new()));

        let stages_e = stages.clone();
        let (excl_done_tx, excl_done_rx) = oneshot::channel();
        let h_excl = tokio::spawn(async move {
            let g = p_excl.wait().await;
            stages_e.lock().unwrap().push("exclusive_acquired");
            let _ = excl_done_rx.await;
            drop(g);
            stages_e.lock().unwrap().push("exclusive_released");
        });

        let stages_r = stages.clone();
        let h_read = tokio::spawn(async move {
            let _g = p_after_read.wait().await;
            stages_r.lock().unwrap().push("after_read");
        });

        let stages_w = stages.clone();
        let h_write = tokio::spawn(async move {
            let _g = p_after_write.wait().await;
            stages_w.lock().unwrap().push("after_write");
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(stages.lock().unwrap().is_empty());

        drop(g_a);
        drop(g_b);

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(*stages.lock().unwrap(), vec!["exclusive_acquired"]);

        let _ = excl_done_tx.send(());
        h_excl.await.unwrap();

        h_read.await.unwrap();
        h_write.await.unwrap();

        let recorded = stages.lock().unwrap().clone();
        assert_eq!(recorded[0], "exclusive_acquired");
        assert_eq!(recorded[1], "exclusive_released");
        assert!(recorded[2..].contains(&"after_read"));
        assert!(recorded[2..].contains(&"after_write"));
    }

    #[tokio::test]
    async fn reserve_preserves_fifo_order_regardless_of_wait_poll_order() {
        let mgr = FileOpLock::new();
        let held = mgr.wait_for_path("a.rs").await;

        let p1 = mgr.reserve_write_path("a.rs");
        let p2 = mgr.reserve_shared_path("a.rs");

        let order = Arc::new(std::sync::Mutex::new(Vec::new()));

        let order2 = order.clone();
        let h2 = tokio::spawn(async move {
            let _g = p2.wait().await;
            order2.lock().unwrap().push("second");
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let order1 = order.clone();
        let h1 = tokio::spawn(async move {
            let _g = p1.wait().await;
            order1.lock().unwrap().push("first");
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        drop(held);

        h1.await.unwrap();
        h2.await.unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["first", "second"]);
    }

    #[tokio::test]
    async fn dropping_pending_lock_without_waiting_unblocks_queue() {
        // (a) drop p_unused before dropping held guard
        let mgr = FileOpLock::new();
        let held = mgr.wait_for_path("a.rs").await;
        let p_unused = mgr.reserve_write_path("a.rs");
        let p_next = mgr.reserve_shared_path("a.rs");
        drop(p_unused);
        drop(held);
        tokio::time::timeout(std::time::Duration::from_millis(100), p_next.wait())
            .await
            .expect("p_next acquires after p_unused dropped before held");

        // (b) drop held first so p_unused is promoted/awakened inside LockInner, then drop p_unused without .wait()
        let mgr = FileOpLock::new();
        let held = mgr.wait_for_path("a.rs").await;
        let p_unused = mgr.reserve_write_path("a.rs");
        let p_next = mgr.reserve_shared_path("a.rs");
        drop(held);
        drop(p_unused);
        tokio::time::timeout(std::time::Duration::from_millis(100), p_next.wait())
            .await
            .expect("p_next acquires after promoted p_unused dropped without wait");

        // Immediate-ready PendingFileOpLock dropped without .wait()
        let mgr = FileOpLock::new();
        let p_immediate = mgr.reserve_write_path("a.rs");
        assert!(p_immediate.is_ready());
        drop(p_immediate);
        let p_after = mgr.reserve_write_path("a.rs");
        assert!(p_after.is_ready());
        let _g = tokio::time::timeout(std::time::Duration::from_millis(100), p_after.wait())
            .await
            .expect("p_after acquires immediately");
    }

    #[tokio::test]
    async fn releaser_releases_active_holder_and_late_guard_drop_is_noop() {
        let mgr = FileOpLock::new();
        let p = mgr.reserve_shared_path("a.rs");
        let r = p.releaser();
        let g = p.wait().await;

        let w1 = mgr.reserve_write_path("a.rs");
        let w2 = mgr.reserve_write_path("a.rs");
        assert!(!w1.is_ready());
        assert!(!w2.is_ready());

        let (w1_acquired_tx, w1_acquired_rx) = oneshot::channel();
        let (release_w1_tx, release_w1_rx) = oneshot::channel();
        let h_w1 = tokio::spawn(async move {
            let g_w1 = w1.wait().await;
            let _ = w1_acquired_tx.send(());
            let _ = release_w1_rx.await;
            drop(g_w1);
        });

        r.release_if_active();

        tokio::time::timeout(std::time::Duration::from_millis(100), w1_acquired_rx)
            .await
            .expect("w1 should acquire within 100ms after releaser")
            .unwrap();

        let (w2_acquired_tx, mut w2_acquired_rx) = oneshot::channel();
        let h_w2 = tokio::spawn(async move {
            let _g_w2 = w2.wait().await;
            let _ = w2_acquired_tx.send(());
        });

        // Late drop of g: must be no-op and must NOT release w1's lock
        drop(g);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            w2_acquired_rx.try_recv().is_err(),
            "w2 must not acquire while w1 is held despite late g drop"
        );

        // Now release w1
        let _ = release_w1_tx.send(());
        h_w1.await.unwrap();

        tokio::time::timeout(std::time::Duration::from_millis(100), &mut w2_acquired_rx)
            .await
            .expect("w2 acquires after w1 released")
            .unwrap();
        h_w2.await.unwrap();
    }

    #[tokio::test]
    async fn releaser_is_noop_for_queued_waiter() {
        let mgr = FileOpLock::new();
        let g = mgr.wait_for_path("a.rs").await;

        let p = mgr.reserve_shared_path("a.rs");
        assert!(!p.is_ready());

        p.releaser().release_if_active();

        drop(g);

        let guard = tokio::time::timeout(std::time::Duration::from_millis(100), p.wait())
            .await
            .expect("should acquire without timeout");
        drop(guard);
    }

    #[tokio::test]
    async fn shared_read_runs_concurrently_with_shared_read_and_shared_path() {
        let mgr = FileOpLock::new();
        let p1 = mgr.reserve_shared_read();
        let p2 = mgr.reserve_shared_read();
        let p3 = mgr.reserve_shared_path("a.rs");

        assert!(p1.is_ready());
        assert!(p2.is_ready());
        assert!(p3.is_ready());

        let g1 = p1.wait().await;
        let g2 = p2.wait().await;
        let g3 = p3.wait().await;

        let g4 = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            mgr.wait_for_shared_read(),
        )
        .await
        .expect("wait_for_shared_read should acquire immediately while shared reads are held");

        drop((g1, g2, g3, g4));
    }

    #[tokio::test]
    async fn shared_read_conflicts_with_write_path_and_exclusive() {
        let mgr = FileOpLock::new();
        let g_read = mgr.wait_for_shared_read().await;
        let p_write = mgr.reserve_write_path("any.rs");
        let p_excl = mgr.reserve_exclusive();
        assert!(!p_write.is_ready());
        assert!(!p_excl.is_ready());
        drop(p_write);
        drop(p_excl);
        drop(g_read);

        let g_write = mgr.wait_for_path("any.rs").await;
        let p_read = mgr.reserve_shared_read();
        assert!(!p_read.is_ready());
        drop(p_read);
        drop(g_write);

        let g_excl = mgr.wait_for_exclusive().await;
        let p_read2 = mgr.reserve_shared_read();
        assert!(!p_read2.is_ready());
        drop(p_read2);
        drop(g_excl);
    }

    #[tokio::test]
    async fn shared_read_waits_behind_queued_write_path_without_starvation() {
        let mgr = FileOpLock::new();
        let g_path = mgr.wait_for_shared_path("a.rs").await;

        let p_writer = mgr.reserve_write_path("a.rs");
        assert!(!p_writer.is_ready());
        let p_shared_read = mgr.reserve_shared_read();
        assert!(!p_shared_read.is_ready());

        let order = Arc::new(std::sync::Mutex::new(Vec::new()));

        let order_w = order.clone();
        let h_writer = tokio::spawn(async move {
            let _g = p_writer.wait().await;
            order_w.lock().unwrap().push("writer");
        });

        let order_r = order.clone();
        let h_reader = tokio::spawn(async move {
            let _g = p_shared_read.wait().await;
            order_r.lock().unwrap().push("shared_read");
        });

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(g_path);

        h_writer.await.unwrap();
        h_reader.await.unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["writer", "shared_read"]);
    }

    #[tokio::test]
    async fn releaser_releases_active_shared_read_holder() {
        let mgr = FileOpLock::new();
        let p = mgr.reserve_shared_read();
        let r = p.releaser();
        let g = p.wait().await;

        let w = mgr.reserve_write_path("a.rs");
        let w2 = mgr.reserve_write_path("a.rs");
        assert!(!w.is_ready());
        assert!(!w2.is_ready());

        let (w_acquired_tx, w_acquired_rx) = oneshot::channel();
        let (release_w_tx, release_w_rx) = oneshot::channel();
        let h_w = tokio::spawn(async move {
            let g_w = w.wait().await;
            let _ = w_acquired_tx.send(());
            let _ = release_w_rx.await;
            drop(g_w);
        });

        r.release_if_active();

        tokio::time::timeout(std::time::Duration::from_millis(100), w_acquired_rx)
            .await
            .expect("w should acquire within 100ms after releaser")
            .unwrap();

        let (w2_acquired_tx, mut w2_acquired_rx) = oneshot::channel();
        let h_w2 = tokio::spawn(async move {
            let _g_w2 = w2.wait().await;
            let _ = w2_acquired_tx.send(());
        });

        // Late drop of g must be a no-op and must not release w.
        drop(g);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            w2_acquired_rx.try_recv().is_err(),
            "w2 must not acquire while w is held despite late g drop"
        );

        let _ = release_w_tx.send(());
        h_w.await.unwrap();

        tokio::time::timeout(std::time::Duration::from_millis(100), &mut w2_acquired_rx)
            .await
            .expect("w2 acquires after w released")
            .unwrap();
        h_w2.await.unwrap();
    }

    #[tokio::test]
    async fn upgrade_to_exclusive_keeps_already_queued_writer_blocked() {
        let mgr = FileOpLock::new();
        let r1 = mgr.wait_for_shared_read().await;

        let w = mgr.reserve_exclusive();
        assert!(
            !w.is_ready(),
            "queued writer must wait behind shared reader"
        );
        let (w_acquired_tx, mut w_acquired_rx) = oneshot::channel();
        let h_w = tokio::spawn(async move {
            let _g_w = w.wait().await;
            let _ = w_acquired_tx.send(());
        });

        let pending_upgrade = r1.upgrade_to_exclusive();
        assert!(
            pending_upgrade.is_ready(),
            "sole reader upgrading to exclusive should acquire immediately without waking queued writer"
        );
        let excl_guard = pending_upgrade.wait().await;

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(
            w_acquired_rx.try_recv().is_err(),
            "already-queued exclusive writer must NOT overtake upgraded guard"
        );

        drop(excl_guard);
        tokio::time::timeout(std::time::Duration::from_millis(200), w_acquired_rx)
            .await
            .expect("queued writer acquires once upgraded exclusive guard drops")
            .unwrap();
        h_w.await.unwrap();
    }

    #[tokio::test]
    async fn upgrade_to_exclusive_with_concurrent_reader_runs_before_queued_writer() {
        // Sub-case A: second reader stays read-only and drops; first upgrade wakes before queued writer.
        {
            let mgr = FileOpLock::new();
            let r1 = mgr.wait_for_shared_read().await;
            let r2 = mgr.wait_for_shared_read().await;

            let w3 = mgr.reserve_exclusive();
            assert!(!w3.is_ready());
            let upg1 = r1.upgrade_to_exclusive();
            assert!(
                !upg1.is_ready(),
                "must wait while r2 still holds shared read"
            );

            let order = Arc::new(std::sync::Mutex::new(Vec::new()));
            let order_u1 = order.clone();
            let h_u1 = tokio::spawn(async move {
                let g = upg1.wait().await;
                order_u1.lock().unwrap().push("upg1");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                drop(g);
            });
            let order_w3 = order.clone();
            let h_w3 = tokio::spawn(async move {
                let _g = w3.wait().await;
                order_w3.lock().unwrap().push("w3");
            });

            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            drop(r2);

            h_u1.await.unwrap();
            h_w3.await.unwrap();
            assert_eq!(*order.lock().unwrap(), vec!["upg1", "w3"]);
        }

        // Sub-case B: both concurrent readers upgrade; neither deadlocks and both run ahead of queued writer.
        {
            let mgr = FileOpLock::new();
            let r1 = mgr.wait_for_shared_read().await;
            let r2 = mgr.wait_for_shared_read().await;

            let w3 = mgr.reserve_exclusive();
            let upg1 = r1.upgrade_to_exclusive();
            let upg2 = r2.upgrade_to_exclusive();
            assert!(!upg1.is_ready());
            assert!(
                !upg2.is_ready(),
                "second upgrade must queue behind first upgrade, not steal exclusive lock"
            );

            let order = Arc::new(std::sync::Mutex::new(Vec::new()));
            let order_u1 = order.clone();
            let h_u1 = tokio::spawn(async move {
                let g = upg1.wait().await;
                order_u1.lock().unwrap().push("upg1");
                drop(g);
            });
            let order_u2 = order.clone();
            let h_u2 = tokio::spawn(async move {
                let g = upg2.wait().await;
                order_u2.lock().unwrap().push("upg2");
                drop(g);
            });
            let order_w3 = order.clone();
            let h_w3 = tokio::spawn(async move {
                let _g = w3.wait().await;
                order_w3.lock().unwrap().push("w3");
            });

            tokio::time::timeout(std::time::Duration::from_millis(300), async {
                h_u1.await.unwrap();
                h_u2.await.unwrap();
                h_w3.await.unwrap();
            })
            .await
            .expect("both upgrades and queued writer must complete without deadlock");
            assert_eq!(*order.lock().unwrap(), vec!["upg1", "upg2", "w3"]);
        }
    }
}
