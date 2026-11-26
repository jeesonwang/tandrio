//! Serializes concurrent mutating tool calls.
//!
//! Exclusive waiters stay ahead of later per-path grants so bash cannot start
//! while a write is only queued. Waiter Drop releases a grant even if the task
//! is aborted between oneshot send and guard construction.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use protocol::ExecutionOwner;

use crate::backends::{BackendAuthorityId, WriteReceipt};

#[derive(Clone)]
pub struct FileOpLock {
    inner: Arc<Mutex<LockInner>>,
    next_id: Arc<AtomicU64>,
}

struct LockInner {
    locked_files: HashMap<String, u64>,
    exclusive_owner: Option<u64>,
    wait_queue: VecDeque<QueuedWaiter>,
    /// Task that holds each grant. Same-task reentry must not deadlock.
    holders: HashMap<u64, String>,
}

struct QueuedWaiter {
    id: u64,
    kind: WaitKind,
    tx: oneshot::Sender<()>,
}

enum WaitKind {
    File(String),
    Exclusive,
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
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LockInner {
                locked_files: HashMap::new(),
                exclusive_owner: None,
                wait_queue: VecDeque::new(),
                holders: HashMap::new(),
            })),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn ptr_eq(left: &Self, right: &Self) -> bool {
        Arc::ptr_eq(&left.inner, &right.inner)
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
        inner.locked_files.retain(|_, owner| *owner != id);
        if inner.exclusive_owner == Some(id) {
            inner.exclusive_owner = None;
        }
        inner.holders.remove(&id);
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
            Some(path) => inner.locked_files.get(path).copied().is_some_and(held),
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

    /// Acquire a per-path lock. Blocks if an exclusive lock is active, the same
    /// path is already locked, or an exclusive waiter is ahead in the queue.
    pub async fn wait_for_path(&self, path: &str) -> FileOpLockGuard {
        if self.held_by_current_task(Some(path)) {
            return self.guard(0, false);
        }
        let id = self.alloc_id();
        let rx = {
            let mut inner = self.lock_inner();
            let needs_wait = inner.exclusive_owner.is_some()
                || inner.locked_files.contains_key(path)
                || inner.has_exclusive_waiter_ahead();
            if needs_wait {
                let (tx, rx) = oneshot::channel();
                inner.wait_queue.push_back(QueuedWaiter {
                    id,
                    kind: WaitKind::File(path.to_string()),
                    tx,
                });
                Some(rx)
            } else {
                inner.locked_files.insert(path.to_string(), id);
                None
            }
        };
        if let Some(rx) = rx {
            let mut ticket = WaiterTicket {
                manager: self.clone(),
                id,
                disarmed: false,
            };
            let _ = rx.await;
            ticket.disarmed = true;
        }
        self.guard(id, true)
    }

    /// Acquire an exclusive lock. Blocks until all per-path locks are released
    /// and no other exclusive lock is active.
    pub async fn wait_for_exclusive(&self) -> FileOpLockGuard {
        if self.held_by_current_task(None) && self.lock_inner().exclusive_owner.is_some() {
            return self.guard(0, false);
        }
        let id = self.alloc_id();
        let rx = {
            let mut inner = self.lock_inner();
            let needs_wait = inner.exclusive_owner.is_some() || !inner.locked_files.is_empty();
            if needs_wait {
                let (tx, rx) = oneshot::channel();
                inner.wait_queue.push_back(QueuedWaiter {
                    id,
                    kind: WaitKind::Exclusive,
                    tx,
                });
                Some(rx)
            } else {
                inner.exclusive_owner = Some(id);
                None
            }
        };
        if let Some(rx) = rx {
            let mut ticket = WaiterTicket {
                manager: self.clone(),
                id,
                disarmed: false,
            };
            let _ = rx.await;
            ticket.disarmed = true;
        }
        self.guard(id, true)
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

impl Drop for FileOpLockGuard {
    fn drop(&mut self) {
        if self.release {
            self.manager.release_id(self.id);
        }
    }
}

impl LockInner {
    fn has_exclusive_waiter_ahead(&self) -> bool {
        self.wait_queue
            .iter()
            .any(|w| matches!(w.kind, WaitKind::Exclusive))
    }

    fn process_queue(&mut self) {
        while let Some(front) = self.wait_queue.front() {
            match &front.kind {
                WaitKind::Exclusive => {
                    if !self.locked_files.is_empty() || self.exclusive_owner.is_some() {
                        break;
                    }
                    if let Some(QueuedWaiter { id, tx, .. }) = self.wait_queue.pop_front() {
                        self.exclusive_owner = Some(id);
                        if tx.send(()).is_err() {
                            self.exclusive_owner = None;
                            continue;
                        }
                    }
                    break;
                }
                WaitKind::File(path) => {
                    if self.exclusive_owner.is_some() || self.locked_files.contains_key(path) {
                        break;
                    }
                    let path = path.clone();
                    if let Some(QueuedWaiter { id, tx, .. }) = self.wait_queue.pop_front() {
                        self.locked_files.insert(path.clone(), id);
                        if tx.send(()).is_err() {
                            self.locked_files.remove(&path);
                            continue;
                        }
                    }
                }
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
    #[allow(dead_code)]
    owner: ExecutionOwner,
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
        owner: &ExecutionOwner,
    ) -> Option<TrackedWorkspaceWrite> {
        self.try_begin_tracked_key(quarantine_key(authority, path), operation_id, owner, None)
    }

    /// Reserve a verified local file identity independently of path spellings.
    pub fn try_begin_tracked_local_file(
        &self,
        authority: &BackendAuthorityId,
        device: u64,
        inode: u64,
        operation_id: &str,
        owner: &ExecutionOwner,
    ) -> Option<TrackedWorkspaceWrite> {
        self.try_begin_tracked_key(
            local_file_key(authority, device, inode),
            operation_id,
            owner,
            None,
        )
    }

    /// Reserve a local file identity pinned to an open descriptor so unlinked
    /// inodes can be evicted before the OS reuses them.
    pub fn try_begin_tracked_local_file_pinned(
        &self,
        authority: &BackendAuthorityId,
        pin: &LocalFilePin,
        operation_id: &str,
        owner: &ExecutionOwner,
    ) -> Option<TrackedWorkspaceWrite> {
        self.try_begin_tracked_key(
            local_file_key(authority, pin.device(), pin.inode()),
            operation_id,
            owner,
            Some(pin.clone()),
        )
    }

    fn try_begin_tracked_key(
        &self,
        key: QuarantineKey,
        operation_id: &str,
        owner: &ExecutionOwner,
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
                owner: owner.clone(),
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
        owner: &ExecutionOwner,
    ) {
        self.note_unconfirmed_key(quarantine_key(authority, path), operation_id, owner, None);
    }

    pub fn note_unconfirmed_local_file(
        &self,
        authority: &BackendAuthorityId,
        device: u64,
        inode: u64,
        operation_id: &str,
        owner: &ExecutionOwner,
    ) {
        self.note_unconfirmed_key(
            local_file_key(authority, device, inode),
            operation_id,
            owner,
            None,
        );
    }

    pub fn note_unconfirmed_local_file_pinned(
        &self,
        authority: &BackendAuthorityId,
        pin: &LocalFilePin,
        operation_id: &str,
        owner: &ExecutionOwner,
    ) {
        self.note_unconfirmed_key(
            local_file_key(authority, pin.device(), pin.inode()),
            operation_id,
            owner,
            Some(pin.clone()),
        );
    }

    fn note_unconfirmed_key(
        &self,
        key: QuarantineKey,
        operation_id: &str,
        owner: &ExecutionOwner,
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
            owner: owner.clone(),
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
}
