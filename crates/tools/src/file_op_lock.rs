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

struct QuarantineEntry {
    operation_id: String,
    #[allow(dead_code)]
    owner: ExecutionOwner,
}

/// One path lock per file authority in this process, plus unconfirmed-write quarantine.
pub struct WorkspaceMutationCoordinator {
    locks: Mutex<HashMap<String, FileOpLock>>,
    quarantine: Mutex<HashMap<(String, String), QuarantineEntry>>,
}

impl WorkspaceMutationCoordinator {
    fn new() -> Self {
        Self {
            locks: Mutex::new(HashMap::new()),
            quarantine: Mutex::new(HashMap::new()),
        }
    }

    pub fn lock_for(&self, authority: &BackendAuthorityId) -> FileOpLock {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks
            .entry(authority.clone())
            .or_insert_with(FileOpLock::new)
            .clone()
    }

    pub fn note_unconfirmed(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
        owner: &ExecutionOwner,
    ) {
        self.quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                quarantine_key(authority, path),
                QuarantineEntry {
                    operation_id: operation_id.to_string(),
                    owner: owner.clone(),
                },
            );
    }

    /// An explicit receipt is proof the write finished. A different operation does not clear it.
    pub fn clear_receipt(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        receipt: &WriteReceipt,
    ) -> bool {
        let key = quarantine_key(authority, path);
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = quarantine.get(&key) else {
            return false;
        };
        if entry.operation_id != receipt.operation_id {
            return false;
        }
        quarantine.remove(&key);
        true
    }

    /// The server rejected the write. A timeout is not this proof.
    pub fn clear_rejected(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
    ) -> bool {
        let key = quarantine_key(authority, path);
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = quarantine.get(&key) else {
            return false;
        };
        if entry.operation_id != operation_id {
            return false;
        }
        quarantine.remove(&key);
        true
    }

    /// Cancelled while the caller's token is cancelled. A timeout is not this proof.
    pub fn clear_proved_stop(
        &self,
        authority: &BackendAuthorityId,
        path: &Path,
        operation_id: &str,
        cancel: &CancellationToken,
    ) -> bool {
        if !cancel.is_cancelled() {
            return false;
        }
        let key = quarantine_key(authority, path);
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = quarantine.get(&key) else {
            return false;
        };
        if entry.operation_id != operation_id {
            return false;
        }
        quarantine.remove(&key);
        true
    }

    pub fn note_reread(&self, _authority: &BackendAuthorityId, _path: &Path) {}

    pub fn note_timeout(&self, _authority: &BackendAuthorityId, _path: &Path) {}

    pub fn is_quarantined(&self, authority: &BackendAuthorityId, path: &Path) -> bool {
        self.quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&quarantine_key(authority, path))
    }
}

fn quarantine_key(authority: &str, path: &Path) -> (String, String) {
    (authority.to_string(), path.to_string_lossy().into_owned())
}

pub fn workspace_mutations() -> &'static WorkspaceMutationCoordinator {
    static COORDINATOR: OnceLock<WorkspaceMutationCoordinator> = OnceLock::new();
    COORDINATOR.get_or_init(WorkspaceMutationCoordinator::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex as TokioMutex;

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
}
