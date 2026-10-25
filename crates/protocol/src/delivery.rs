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

#[derive(Debug)]
pub struct ContentBudget {
    max_items: usize,
    max_bytes: usize,
    inner: Mutex<BudgetInner>,
}

impl ContentBudget {
    pub fn new(max_items: usize, max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            max_items,
            max_bytes,
            inner: Mutex::new(BudgetInner { items: 0, bytes: 0 }),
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

    fn release(&self, items: usize, bytes: usize) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.items = guard.items.saturating_sub(items);
        guard.bytes = guard.bytes.saturating_sub(bytes);
    }
}

/// Guard for one reservation. Not [`Clone`]: [`Self::transfer`] moves it and
/// [`Self::split`] partitions it. Drop of the last owner returns the quota.
pub struct ContentReservation {
    pub(crate) budget: Arc<ContentBudget>,
    pub(crate) items: usize,
    pub(crate) bytes: usize,
    pub(crate) return_to: Option<std::sync::Weak<crate::ContentWorkspace>>,
}

impl ContentReservation {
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

    /// Move the guard. The source is empty, so its drop does not refund twice.
    pub fn transfer(mut self) -> Self {
        let moved = Self {
            budget: Arc::clone(&self.budget),
            items: self.items,
            bytes: self.bytes,
            return_to: self.return_to.take(),
        };
        self.items = 0;
        self.bytes = 0;
        moved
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
