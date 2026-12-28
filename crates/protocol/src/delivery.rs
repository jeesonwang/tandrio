//! Shared content budget. Only std. One reservation is not cloneable: moving it
//! keeps the guard, and the last owner returns the quota on drop.

use std::cell::RefCell;
use std::fmt;
use std::sync::{Arc, Mutex};

/// Byte cap for one connection. Item accounting is separate from the outbox quota.
pub const CONNECTION_CONTENT_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetSnapshot {
    pub items: usize,
    pub bytes: usize,
    pub max_items: usize,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetExceeded {
    pub requested_items: usize,
    pub requested_bytes: usize,
    pub items: usize,
    pub bytes: usize,
    pub max_items: usize,
    pub max_bytes: usize,
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "content budget exceeded: requested {} items / {} bytes (in use {} items / {} bytes, max {} items / {} bytes)",
            self.requested_items,
            self.requested_bytes,
            self.items,
            self.bytes,
            self.max_items,
            self.max_bytes
        )
    }
}

impl std::error::Error for BudgetExceeded {}

#[derive(Debug)]
struct BudgetInner {
    items: usize,
    bytes: usize,
}

type ReliefListener = (BudgetSnapshot, std::sync::Weak<dyn Fn() + Send + Sync>);

#[derive(Debug)]
pub struct ContentBudget {
    max_items: usize,
    max_bytes: usize,
    inner: Mutex<BudgetInner>,
    relief: Mutex<Vec<ReliefListener>>,
}

impl ContentBudget {
    pub fn new(max_items: usize, max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            max_items,
            max_bytes,
            inner: Mutex::new(BudgetInner { items: 0, bytes: 0 }),
            relief: Default::default(),
        })
    }

    pub fn try_reserve(
        self: &Arc<Self>,
        items: usize,
        bytes: usize,
    ) -> Result<ContentReservation, BudgetExceeded> {
        if let Some(result) = crate::content_workspace::reserve_current(self, items, bytes) {
            return result;
        }
        self.reserve_direct(items, bytes)
    }

    pub(crate) fn reserve_direct(
        self: &Arc<Self>,
        items: usize,
        bytes: usize,
    ) -> Result<ContentReservation, BudgetExceeded> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(next_items) = guard.items.checked_add(items) else {
            return Err(self.exceeded(items, bytes, guard.items, guard.bytes));
        };
        let Some(next_bytes) = guard.bytes.checked_add(bytes) else {
            return Err(self.exceeded(items, bytes, guard.items, guard.bytes));
        };
        if next_items > self.max_items || next_bytes > self.max_bytes {
            return Err(self.exceeded(items, bytes, guard.items, guard.bytes));
        }
        guard.items = next_items;
        guard.bytes = next_bytes;
        Ok(ContentReservation {
            budget: Arc::clone(self),
            items,
            bytes,
            return_to: None,
        })
    }

    /// Fund shared byte storage from the connection without using an entered
    /// producer's prepaid workspace.
    pub fn try_reserve_shared_bytes(
        self: &Arc<Self>,
        bytes: usize,
    ) -> Result<ContentReservation, BudgetExceeded> {
        self.reserve_direct(0, bytes)
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        BudgetSnapshot {
            items: guard.items,
            bytes: guard.bytes,
            max_items: self.max_items,
            max_bytes: self.max_bytes,
        }
    }

    pub(crate) fn exceeded(
        &self,
        requested_items: usize,
        requested_bytes: usize,
        items: usize,
        bytes: usize,
    ) -> BudgetExceeded {
        BudgetExceeded {
            requested_items,
            requested_bytes,
            items,
            bytes,
            max_items: self.max_items,
            max_bytes: self.max_bytes,
        }
    }

    /// One-shot, weak subscription. Register after temporary claims have dropped.
    pub fn on_relief(&self, baseline: BudgetSnapshot, callback: &Arc<dyn Fn() + Send + Sync>) {
        let mut listeners = self.relief.lock().unwrap_or_else(|p| p.into_inner());
        listeners.retain(|(_, cb)| cb.strong_count() > 0);
        listeners.push((baseline, Arc::downgrade(callback)));
        drop(listeners);
        self.notify_relief();
    }

    fn notify_relief(&self) {
        let mut listeners = self.relief.lock().unwrap_or_else(|p| p.into_inner());
        if listeners.is_empty() {
            return;
        }
        let now = self.snapshot();
        let mut ready = Vec::new();
        listeners.retain(|(prior, cb)| {
            let Some(cb) = cb.upgrade() else { return false };
            if now.bytes < prior.bytes || now.items < prior.items {
                ready.push(cb);
                return false;
            }
            true
        });
        drop(listeners);
        for cb in ready {
            cb()
        }
    }

    fn release(&self, items: usize, bytes: usize) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.items = guard.items.saturating_sub(items);
        guard.bytes = guard.bytes.saturating_sub(bytes);
        drop(guard);
        self.notify_relief();
    }
}

/// Guard for one reservation. Not [`Clone`]: [`Self::transfer`] moves it and
/// [`Self::split`] partitions it. Drop returns the quota unless explicitly forfeited.
pub struct ContentReservation {
    pub(crate) budget: Arc<ContentBudget>,
    pub(crate) items: usize,
    pub(crate) bytes: usize,
    pub(crate) return_to: Option<std::sync::Weak<crate::ContentWorkspace>>,
}

impl ContentReservation {
    /// The existing ledger carried by this owner. No new budget is created.
    pub fn budget(&self) -> &Arc<ContentBudget> {
        &self.budget
    }

    /// Identity check for transferring an already paid owner between consumers.
    pub fn belongs_to(&self, budget: &Arc<ContentBudget>) -> bool {
        Arc::ptr_eq(&self.budget, budget)
    }

    pub fn items(&self) -> usize {
        self.items
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Leave this usage charged for the remaining lifetime of the budget.
    /// Use only when cleanup cannot be confirmed and no owner can retry it.
    /// The reservation still drops its references to the budget and workspace.
    pub fn forfeit(mut self) {
        self.items = 0;
        self.bytes = 0;
    }

    /// Join only credits with the same ledger and exact refund destination.
    /// Unlike `merge_owned`, this preserves an entered workspace's refund.
    pub fn merge_same_owner(&mut self, other: &mut Self) -> Result<(), BudgetExceeded> {
        let same_owner = match (&self.return_to, &other.return_to) {
            (None, None) => true,
            (Some(left), Some(right)) => std::sync::Weak::ptr_eq(left, right),
            _ => false,
        };
        if !same_owner {
            return Err(self
                .budget
                .exceeded(other.items, other.bytes, self.items, self.bytes));
        }
        self.merge_balances(other)
    }

    /// Join credits into one actual long-lived allocation owner. Validation is
    /// atomic: a foreign ledger or overflow leaves both reservations unchanged.
    /// A successful join detaches weak processing-workspace return links; the
    /// actual final owner releases directly to the original shared ledger.
    pub fn merge_owned(&mut self, other: &mut Self) -> Result<(), BudgetExceeded> {
        self.merge_balances(other)?;
        self.return_to = None;
        other.return_to = None;
        Ok(())
    }

    fn merge_balances(&mut self, other: &mut Self) -> Result<(), BudgetExceeded> {
        let items = self.items.checked_add(other.items);
        let bytes = self.bytes.checked_add(other.bytes);
        if !Arc::ptr_eq(&self.budget, &other.budget) || items.is_none() || bytes.is_none() {
            return Err(self
                .budget
                .exceeded(other.items, other.bytes, self.items, self.bytes));
        }
        self.items = items.expect("checked above");
        self.bytes = bytes.expect("checked above");
        other.items = 0;
        other.bytes = 0;
        Ok(())
    }

    /// Transfer a reservation into the actual long-lived allocation owner.
    /// Its final Drop releases to this same ledger, rather than retaining old
    /// storage capacity in a still-live processing workspace. No balance moves.
    pub fn into_storage(mut self) -> Self {
        self.return_to = None;
        self
    }

    /// Move the guard, preserving its original refund destination.
    pub fn transfer(self) -> Self {
        self
    }

    /// Partition this reservation. The split piece does not charge the budget again.
    pub fn split(&mut self, items: usize, bytes: usize) -> Result<Self, BudgetExceeded> {
        if items > self.items || bytes > self.bytes {
            return Err(self.budget.exceeded(items, bytes, self.items, self.bytes));
        }
        self.items -= items;
        self.bytes -= bytes;
        Ok(Self {
            budget: Arc::clone(&self.budget),
            items,
            bytes,
            return_to: self.return_to.clone(),
        })
    }
}

impl Drop for ContentReservation {
    fn drop(&mut self) {
        if self.items == 0 && self.bytes == 0 {
            return;
        }
        if let Some(workspace) = self.return_to.take().and_then(|weak| weak.upgrade()) {
            workspace.recycle(Self {
                budget: Arc::clone(&self.budget),
                items: std::mem::take(&mut self.items),
                bytes: std::mem::take(&mut self.bytes),
                return_to: None,
            });
            return;
        }
        self.budget.release(self.items, self.bytes);
        self.items = 0;
        self.bytes = 0;
    }
}

thread_local! {
    static ENCODE_BUDGET: RefCell<Option<Arc<ContentBudget>>> = const { RefCell::new(None) };
    static ENCODE_HELD: RefCell<Vec<ContentReservation>> = const { RefCell::new(Vec::new()) };
}

/// Install the budget used by JSON and pixel copies on this thread.
pub fn enter_encode_budget(budget: Option<Arc<ContentBudget>>) {
    ENCODE_BUDGET.with(|slot| *slot.borrow_mut() = budget);
}

/// Take copies reserved since [`enter_encode_budget`]. Clears the thread budget.
pub fn take_encode_charges() -> Result<Vec<ContentReservation>, BudgetExceeded> {
    let held = ENCODE_HELD.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
    ENCODE_BUDGET.with(|slot| *slot.borrow_mut() = None);
    Ok(held)
}

/// Reserve `bytes` against the thread encode budget. No budget is a no-op.
pub fn charge_copy(bytes: usize) -> Result<(), BudgetExceeded> {
    if let Some(reservation) = reserve_encode_copy(bytes)? {
        keep_encode_copy(reservation);
    }
    Ok(())
}

pub(crate) fn reserve_encode_copy(
    bytes: usize,
) -> Result<Option<ContentReservation>, BudgetExceeded> {
    ENCODE_BUDGET.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|budget| budget.try_reserve(1, bytes))
            .transpose()
    })
}
pub(crate) fn keep_encode_copy(reservation: ContentReservation) {
    ENCODE_HELD.with(|held| held.borrow_mut().push(reservation));
}

#[cfg(test)]
mod storage_owner_tests {
    use super::*;

    #[test]
    fn forfeiting_workspace_credit_keeps_only_the_unconfirmed_charge() {
        let budget = ContentBudget::new(2, 4096);
        let workspace = crate::ContentWorkspace::reserve_with_items(&budget, 2, 512).unwrap();
        workspace.take(1, 128).unwrap().forfeit();
        assert_eq!(Arc::weak_count(&workspace), 0);
        assert!(workspace.take(0, 385).is_err());
        drop(workspace);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (1, 128));
        assert_eq!(Arc::strong_count(&budget), 1);
    }

    #[test]
    fn same_owner_merge_preserves_workspace_refund_and_rejects_foreign_owners() {
        let budget = ContentBudget::new(8, 4096);
        let first = crate::ContentWorkspace::reserve(&budget, 1024).unwrap();
        let second = crate::ContentWorkspace::reserve(&budget, 512).unwrap();
        let mut a = first.take(0, 300).unwrap();
        let mut b = first.take(0, 200).unwrap();
        let mut foreign = second.take(0, 200).unwrap();
        let before = (a.bytes(), foreign.bytes(), budget.snapshot());
        assert!(a.merge_same_owner(&mut foreign).is_err());
        assert_eq!((a.bytes(), foreign.bytes(), budget.snapshot()), before);
        a.merge_same_owner(&mut b).unwrap();
        assert_eq!((a.bytes(), b.bytes()), (500, 0));
        drop((a, b));
        let reused = first.take(0, 1024).unwrap();
        drop((reused, foreign, first, second));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn native_storage_merge_moves_same_ledger_and_rejects_foreign_ledger_atomically() {
        let first = ContentBudget::new(8, 4096);
        let second = ContentBudget::new(8, 4096);
        let mut a = first.try_reserve(1, 100).unwrap();
        let mut b = first.try_reserve(2, 200).unwrap();
        let mut foreign = second.try_reserve(1, 300).unwrap();
        let before = (first.snapshot(), second.snapshot());
        assert!(a.merge_owned(&mut foreign).is_err());
        assert_eq!((first.snapshot(), second.snapshot()), before);
        assert_eq!(
            (a.items(), a.bytes(), foreign.items(), foreign.bytes()),
            (1, 100, 1, 300)
        );
        a.merge_owned(&mut b).unwrap();
        assert_eq!((a.items(), a.bytes(), b.items(), b.bytes()), (3, 300, 0, 0));
        drop(b);
        assert_eq!(first.snapshot(), before.0);
        drop(a);
        assert_eq!((first.snapshot().items, first.snapshot().bytes), (0, 0));
        assert_eq!(second.snapshot(), before.1);
        drop(foreign);
        assert_eq!(second.snapshot().bytes, 0);
    }

    #[test]
    fn native_storage_merge_detaches_actual_storage_from_still_live_source_workspace() {
        let budget = ContentBudget::new(8, 4096);
        let workspace = crate::ContentWorkspace::reserve_with_items(&budget, 2, 1024).unwrap();
        let mut storage = workspace.take(1, 512).unwrap();
        let mut growth = workspace.take(1, 512).unwrap();
        storage.merge_owned(&mut growth).unwrap();
        drop(growth);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        assert!(
            workspace.take(0, 1).is_err(),
            "merged actual storage is not available to its live source"
        );
        drop(storage);
        assert_eq!(
            budget.snapshot().bytes,
            state.max_bytes - 1024,
            "final actual owner returns its quota directly to the shared ledger"
        );
        assert!(workspace.take(0, 1).is_err(), "released actual storage is not silently recycled into an unrelated later source operation");
        drop((pressure, workspace));
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }
}
