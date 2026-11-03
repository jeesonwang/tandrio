//! Path-scoped, external test observations of the original manager and watch.
//! No observer owns a manager lifetime, fabricates a receipt, or reserves content.

use super::{Shared, StopReceipt, SubagentManager};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::watch;

struct Entry {
    id: u64,
    root: PathBuf,
    visit: Arc<dyn Fn(ManagerTestAccess) + Send + Sync>,
}
static ENTRIES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);

/// External test registration, scoped to the real storage directory.
#[doc(hidden)]
pub struct ManagerTestObserver {
    id: u64,
}
impl Drop for ManagerTestObserver {
    fn drop(&mut self) {
        let removed = {
            let mut entries = ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
            entries
                .iter()
                .position(|entry| entry.id == self.id)
                .map(|index| entries.remove(index))
        };
        drop(removed);
    }
}

/// Registers an external observation before constructing the real connection.
/// The callback and its storage are owned by the test, outside the connection.
#[doc(hidden)]
pub fn observe_managers_for_test(
    root: PathBuf,
    visit: impl Fn(ManagerTestAccess) + Send + Sync + 'static,
) -> ManagerTestObserver {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    ENTRIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Entry {
            id,
            root,
            visit: Arc::new(visit),
        });
    ManagerTestObserver { id }
}

/// A weak observation of the actual bound manager; this never keeps it alive.
#[doc(hidden)]
#[derive(Clone)]
pub struct ManagerTestAccess {
    shared: Weak<Shared>,
}
impl ManagerTestAccess {
    pub fn is_alive(&self) -> bool {
        self.shared.strong_count() != 0
    }

    pub fn set_spawn_gate(&self, gate: Option<super::SpawnTestGate>) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        shared.factory.set_return_gate(gate.clone());
        *shared.gate.lock().unwrap_or_else(|e| e.into_inner()) = gate;
        true
    }

    /// Clones the original receiver, never the diagnostic String or receipt value.
    pub fn stop_diagnostics(&self) -> Vec<StopDiagnosticTestWatch> {
        let Some(shared) = self.shared.upgrade() else {
            return Vec::new();
        };
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .runtimes
            .values()
            .filter_map(|runtime| runtime.stop_rx.clone())
            .map(|receipt| StopDiagnosticTestWatch { receipt })
            .collect()
    }
}

/// An additional real reader of the original stop channel. Drop does not ACK.
#[doc(hidden)]
pub struct StopDiagnosticTestWatch {
    receipt: watch::Receiver<StopReceipt>,
}
impl StopDiagnosticTestWatch {
    pub fn has_first_error(&self) -> bool {
        self.receipt.borrow().first_error.is_some()
    }

    /// Borrows the original allocation synchronously; no body copy or async lock.
    pub fn inspect_first_error(&self, inspect: impl FnOnce(Option<&str>)) {
        let receipt = self.receipt.borrow();
        inspect(
            receipt
                .first_error
                .as_ref()
                .and_then(|error| error.error.diagnostic())
                .and_then(tools::Diagnostic::text),
        );
    }

    pub fn first_error_capacity(&self) -> usize {
        self.receipt
            .borrow()
            .first_error
            .as_ref()
            .map_or(0, |error| {
                super::stop_node_bytes()
                    + error
                        .error
                        .diagnostic()
                        .map_or(0, tools::Diagnostic::retained_allocation_bytes)
            })
    }
}

pub(super) fn observe(manager: &SubagentManager) {
    let last = NEXT.load(Ordering::Relaxed);
    let mut after = 0;
    loop {
        // Clone only the callback Arc, then release the registration lock before
        // external code runs. No allocation occurs in this production hook.
        let next = {
            let entries = ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
            entries
                .iter()
                .filter(|entry| {
                    entry.id > after
                        && entry.id < last
                        && manager.shared.parent.parent_path.starts_with(&entry.root)
                })
                .min_by_key(|entry| entry.id)
                .map(|entry| (entry.id, entry.visit.clone()))
        };
        let Some((id, visit)) = next else {
            return;
        };
        after = id;
        visit(ManagerTestAccess {
            shared: Arc::downgrade(&manager.shared),
        });
    }
}
