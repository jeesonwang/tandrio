//! Serializes concurrent mutating tool calls.
//!
//! Exclusive waiters stay ahead of later per-path grants so bash cannot start
//! while a write is only queued. Waiter Drop releases a grant even if the task
//! is aborted between oneshot send and guard construction.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

fn paths_overlap(a: &str, b: &str) -> bool {
    let pa = Path::new(a);
    let pb = Path::new(b);
    pa.starts_with(pb) || pb.starts_with(pa)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WaitKind {
    SharedPath(String),
    WritePath(String),
    Exclusive,
}

impl WaitKind {
    fn conflicts_with(&self, other: &WaitKind) -> bool {
        match (self, other) {
            (WaitKind::Exclusive, _) | (_, WaitKind::Exclusive) => true,
            (WaitKind::SharedPath(_), WaitKind::SharedPath(_)) => false,
            (WaitKind::SharedPath(p1), WaitKind::WritePath(p2))
            | (WaitKind::WritePath(p1), WaitKind::SharedPath(p2))
            | (WaitKind::WritePath(p1), WaitKind::WritePath(p2)) => paths_overlap(p1, p2),
        }
    }
}

#[derive(Clone)]
pub struct FileOpLock {
    inner: Arc<Mutex<LockInner>>,
    next_id: Arc<AtomicU64>,
}

struct LockInner {
    active_path_readers: HashMap<u64, String>,
    active_writers: HashMap<u64, String>,
    exclusive_owner: Option<u64>,
    wait_queue: VecDeque<QueuedWaiter>,
}

struct QueuedWaiter {
    id: u64,
    kind: WaitKind,
    tx: oneshot::Sender<()>,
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
                active_path_readers: HashMap::new(),
                active_writers: HashMap::new(),
                exclusive_owner: None,
                wait_queue: VecDeque::new(),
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
        inner.active_path_readers.remove(&id);
        inner.active_writers.remove(&id);
        if inner.exclusive_owner == Some(id) {
            inner.exclusive_owner = None;
        }
        inner.process_queue();
    }

    fn reserve_kind(&self, kind: WaitKind) -> PendingFileOpLock {
        let id = self.alloc_id();
        let mut inner = self.lock_inner();
        let blocked = inner.conflicts_with_active(&kind)
            || inner.wait_queue.iter().any(|w| w.kind.conflicts_with(&kind));
        if blocked {
            let (tx, rx) = oneshot::channel();
            inner.wait_queue.push_back(QueuedWaiter {
                id,
                kind,
                tx,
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
                })),
            }
        }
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

    pub async fn wait_for_shared_path(&self, path: &str) -> FileOpLockGuard {
        self.reserve_shared_path(path).wait().await
    }

    /// Acquire a per-path lock. Blocks if an exclusive lock is active, the same
    /// path is already locked, or an exclusive waiter is ahead in the queue.
    pub async fn wait_for_path(&self, path: &str) -> FileOpLockGuard {
        self.reserve_write_path(path).wait().await
    }

    /// Acquire an exclusive lock. Blocks until all per-path locks are released
    /// and no other exclusive lock is active.
    pub async fn wait_for_exclusive(&self) -> FileOpLockGuard {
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
}

impl Drop for FileOpLockGuard {
    fn drop(&mut self) {
        self.manager.release_id(self.id);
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
            PendingState::Ready(guard) => guard.take().expect("ready guard present"),
            PendingState::Queued { ticket, rx } => {
                if rx.await.is_err() {
                    unreachable!("PendingFileOpLock waiter dropped before activation");
                }
                ticket.disarmed = true;
                FileOpLockGuard {
                    manager: self.manager.clone(),
                    id: self.id,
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
        let mut inner = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed_reader = inner.active_path_readers.remove(&self.id).is_some();
        let removed_writer = inner.active_writers.remove(&self.id).is_some();
        let removed_exclusive = if inner.exclusive_owner == Some(self.id) {
            inner.exclusive_owner = None;
            true
        } else {
            false
        };
        if removed_reader || removed_writer || removed_exclusive {
            inner.process_queue();
        }
    }
}

impl LockInner {
    fn activate(&mut self, id: u64, kind: &WaitKind) {
        match kind {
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
                !self.active_path_readers.is_empty() || !self.active_writers.is_empty()
            }
            WaitKind::WritePath(p) => {
                self.active_writers.values().any(|w| paths_overlap(w, p))
                    || self.active_path_readers.values().any(|r| paths_overlap(r, p))
            }
            WaitKind::SharedPath(p) => {
                self.active_writers.values().any(|w| paths_overlap(w, p))
            }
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
                || self.wait_queue.range(..i).any(|ahead| ahead.kind.conflicts_with(cand_kind));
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

        let g_blocked = tokio::time::timeout(std::time::Duration::from_millis(50), p_blocked.wait())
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
        let g_sibling = tokio::time::timeout(std::time::Duration::from_millis(50), p_sibling.wait())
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
}
