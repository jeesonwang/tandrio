//! Prepaid processing space for one reliable source token. This moves ordinary
//! ContentReservations; the connection's ContentBudget remains the only ledger.
use std::cell::RefCell;
use std::future::{poll_fn, Future};
use std::sync::{Arc, Mutex};

use crate::{BudgetExceeded, ContentBudget, ContentReservation};

pub struct ContentWorkspace {
    budget: Arc<ContentBudget>,
    available: Mutex<ContentReservation>,
    _metadata: ContentReservation,
}

impl ContentWorkspace {
    /// Admission must call this before enqueue. An explicit existing scope may
    /// fund a child workspace; return-to links are weak, never ownership cycles.
    pub fn reserve(budget: &Arc<ContentBudget>, bytes: usize) -> Result<Arc<Self>, BudgetExceeded> {
        Self::reserve_with_items(budget, 0, bytes)
    }

    /// Known source slots are prepaid with the same root reservation. This is
    /// used by accepted operations whose completion cannot need new quota.
    pub fn reserve_with_items(
        budget: &Arc<ContentBudget>,
        items: usize,
        bytes: usize,
    ) -> Result<Arc<Self>, BudgetExceeded> {
        let metadata_bytes = std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>();
        let mut guard = budget.try_reserve(items, bytes.saturating_add(metadata_bytes))?;
        let metadata = guard.split(0, metadata_bytes)?;
        Ok(Arc::new(Self {
            budget: Arc::clone(budget),
            available: Mutex::new(guard),
            _metadata: metadata,
        }))
    }

    /// Prepare only the missing capacity. The caller commits with `supply`;
    /// dropping this guard rolls admission back without changing this workspace.
    pub fn prepare_capacity(
        &self,
        items: usize,
        bytes: usize,
    ) -> Result<ContentReservation, BudgetExceeded> {
        let available = self.available.lock().unwrap_or_else(|e| e.into_inner());
        self.budget.reserve_direct(
            items.saturating_sub(available.items()),
            bytes.saturating_sub(available.bytes()),
        )
    }

    pub fn supply(&self, guard: ContentReservation) {
        self.recycle(guard);
    }

    /// Return pre-supplied capacity that was not committed back to the ledger.
    pub fn reclaim_unused(&self, items: usize, bytes: usize) {
        let mut available = self.available.lock().unwrap_or_else(|e| e.into_inner());
        let take_items = items.min(available.items());
        let take_bytes = bytes.min(available.bytes());
        if let Ok(guard) = available.split(take_items, take_bytes) {
            drop(guard);
        }
    }

    /// A producer may extend its exact workspace before enqueue, never by
    /// borrowing from another token. Failure leaves the existing owner intact.
    pub fn ensure_available(&self, bytes: usize) -> Result<(), BudgetExceeded> {
        let mut available = self.available.lock().unwrap_or_else(|e| e.into_inner());
        let extra = bytes.saturating_sub(available.bytes());
        if extra != 0 {
            let mut guard = self.budget.reserve_direct(0, extra)?;
            available.bytes += std::mem::take(&mut guard.bytes);
        }
        Ok(())
    }

    /// A handoff can borrow this workspace only for the exact same ledger.
    pub fn belongs_to(&self, budget: &Arc<ContentBudget>) -> bool {
        Arc::ptr_eq(&self.budget, budget)
    }

    /// Split prepaid content for an explicit producer handoff.
    pub fn take(
        self: &Arc<Self>,
        items: usize,
        bytes: usize,
    ) -> Result<ContentReservation, BudgetExceeded> {
        let mut available = self.available.lock().unwrap_or_else(|e| e.into_inner());
        if bytes > available.bytes() {
            let state = self.budget.snapshot();
            return Err(self.budget.exceeded(items, bytes, state.items, state.bytes));
        }
        // The source prepays bytes. Item slots are acquired normally, then
        // retained/reused by this workspace until its exact token retires.
        let extra_items = items.saturating_sub(available.items());
        let mut extra = self.budget.reserve_direct(extra_items, 0)?;
        available.items += std::mem::take(&mut extra.items);
        let mut guard = available.split(items, bytes)?;
        guard.return_to = Some(Arc::downgrade(self));
        Ok(guard)
    }

    pub(crate) fn recycle(&self, mut guard: ContentReservation) {
        debug_assert!(Arc::ptr_eq(&self.budget, &guard.budget));
        debug_assert!(guard.return_to.is_none());
        let mut available = self.available.lock().unwrap_or_else(|e| e.into_inner());
        available.items += std::mem::take(&mut guard.items);
        available.bytes += std::mem::take(&mut guard.bytes);
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<ContentWorkspace>>> = const { RefCell::new(None) };
}

struct Entered(Option<Arc<ContentWorkspace>>);
impl Entered {
    fn enter(workspace: Option<Arc<ContentWorkspace>>) -> Self {
        Self(CURRENT.with(|current| current.replace(workspace)))
    }
}
impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.with(|current| current.replace(self.0.take()));
    }
}

pub(crate) fn reserve_current(
    budget: &Arc<ContentBudget>,
    items: usize,
    bytes: usize,
) -> Option<Result<ContentReservation, BudgetExceeded>> {
    let workspace = CURRENT.with(|current| current.borrow().clone())?;
    Arc::ptr_eq(budget, &workspace.budget).then(|| workspace.take(items, bytes))
}

/// Capture an existing exact-token scope for an explicit, same-ledger handoff.
/// This does not install a scope or implicitly propagate into spawned tasks.
pub fn capture_content_workspace(budget: &Arc<ContentBudget>) -> Option<Arc<ContentWorkspace>> {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .filter(|workspace| workspace.belongs_to(budget))
            .cloned()
    })
}

impl ContentReservation {
    /// Whether refunding this owner could fund a byte-only allocation in the
    /// current scope. The caller must still drop the owner and reserve again.
    pub fn release_can_fund_current_bytes(&self, bytes: usize) -> bool {
        let returning = self.return_to.as_ref().and_then(std::sync::Weak::upgrade);
        let available = match (capture_content_workspace(&self.budget), returning) {
            (Some(current), Some(owner)) if Arc::ptr_eq(&current, &owner) => current
                .available
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .bytes(),
            (None, None) => {
                let budget = self.budget.snapshot();
                budget.max_bytes.saturating_sub(budget.bytes)
            }
            _ => return false,
        };
        bytes <= available.saturating_add(self.bytes())
    }
}

/// Enter explicit prepaid ownership for a synchronous handoff. No context
/// escapes the call, including when the callback unwinds.
pub fn with_content_workspace_sync<T>(
    workspace: Option<&Arc<ContentWorkspace>>,
    apply: impl FnOnce() -> T,
) -> T {
    let _entered = workspace.map(|workspace| Entered::enter(Some(workspace.clone())));
    apply()
}

/// Install credits for exactly one poll, restoring the previous context even
/// on Pending, Ready, or unwind. No borrowed thread state crosses an await;
/// subsequent polls can run on any thread. Spawned tasks do not inherit this.
/// None leaves an enclosing scope intact, for optional receiver integration.
pub async fn with_content_workspace<F: Future>(
    workspace: Option<Arc<ContentWorkspace>>,
    future: F,
) -> F::Output {
    let mut future = std::pin::pin!(future);
    poll_fn(|cx| {
        let _entered = workspace
            .as_ref()
            .map(|workspace| Entered::enter(Some(Arc::clone(workspace))));
        future.as_mut().poll(cx)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll, Wake, Waker};
    struct Noop;
    impl Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }
    fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        let waker = Waker::from(Arc::new(Noop));
        future.poll(&mut Context::from_waker(&waker))
    }
    #[test]
    fn nested_workspace_uses_prepaid_parent_at_full_quota() {
        let budget = ContentBudget::new(4, 4096);
        let parent = ContentWorkspace::reserve_with_items(&budget, 2, 2048).unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        let child = with_content_workspace_sync(Some(&parent), || {
            ContentWorkspace::reserve_with_items(&budget, 1, 512)
        })
        .expect("the explicit parent already paid for its child workspace");
        let owner = child.take(1, 512).unwrap();
        drop((pressure, parent, child));
        assert_eq!(budget.snapshot().bytes, 512);
        assert_eq!(budget.snapshot().items, 1);
        drop(owner);
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }

    #[test]
    fn token_workspace_recycles_temporary_guards_and_releases_only_actual_owners() {
        let budget = ContentBudget::new(100, 4096);
        let workspace = ContentWorkspace::reserve(&budget, 1024).unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        let mut future = Box::pin(with_content_workspace(Some(workspace.clone()), async {
            let temporary = budget.try_reserve(1, 1024).unwrap();
            assert!(budget.try_reserve(0, 1).is_err());
            drop(temporary);
            let mut owner = budget.try_reserve(1, 1024).unwrap();
            let split = owner.split(0, 512).unwrap();
            (owner.transfer(), split)
        }));
        let Poll::Ready((owner, split)) = poll(future.as_mut()) else {
            panic!("ready")
        };
        drop(pressure);
        drop(future);
        // The scoped future retains its argument until it is itself dropped.
        drop(workspace);
        assert_eq!(budget.snapshot().bytes, 1024);
        drop(owner);
        assert_eq!(budget.snapshot().bytes, 512);
        drop(split);
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[test]
    fn scope_restores_nested_budgets_pending_unwind_and_thread_migration() {
        let a = ContentBudget::new(100, 8192);
        let b = ContentBudget::new(100, 8192);
        let wa = ContentWorkspace::reserve(&a, 1024).unwrap();
        let wb = ContentWorkspace::reserve(&b, 1024).unwrap();
        let fill = |budget: &Arc<ContentBudget>| {
            let s = budget.snapshot();
            budget.try_reserve(0, s.max_bytes - s.bytes).unwrap()
        };
        let pa = fill(&a);
        let pb = fill(&b);
        let aa = a.clone();
        let bb = b.clone();
        let mut first = true;
        let mut future = Box::pin(with_content_workspace(
            Some(wa.clone()),
            poll_fn(move |_| {
                assert!(aa.try_reserve(0, 128).is_ok());
                assert!(
                    bb.try_reserve(0, 128).is_err(),
                    "different budget cannot borrow a's credits"
                );
                if std::mem::take(&mut first) {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            }),
        ));
        future = std::thread::spawn(move || {
            assert!(poll(future.as_mut()).is_pending());
            assert!(CURRENT.with(|s| s.borrow().is_none()));
            future
        })
        .join()
        .unwrap();
        std::thread::spawn(move || {
            assert!(poll(future.as_mut()).is_ready());
            assert!(CURRENT.with(|s| s.borrow().is_none()));
        })
        .join()
        .unwrap();
        let mut nested = Box::pin(with_content_workspace(Some(wa.clone()), async {
            with_content_workspace(Some(wb.clone()), async {
                assert!(b.try_reserve(0, 128).is_ok());
                assert!(a.try_reserve(0, 128).is_err());
            })
            .await;
            assert!(a.try_reserve(0, 128).is_ok());
        }));
        assert!(poll(nested.as_mut()).is_ready());
        drop(nested);
        let mut panic_future = Box::pin(with_content_workspace(Some(wa.clone()), async {
            panic!("poll unwind")
        }));
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| poll(panic_future.as_mut())))
                .is_err()
        );
        drop(panic_future);
        assert!(CURRENT.with(|s| s.borrow().is_none()));
        let aa = a.clone();
        let mut spawning = Box::pin(with_content_workspace(Some(wa.clone()), async move {
            assert!(std::thread::spawn(move || aa.try_reserve(0, 1).is_err())
                .join()
                .unwrap());
        }));
        assert!(poll(spawning.as_mut()).is_ready());
        drop(spawning);
        drop(pa);
        drop(pb);
        drop(wa);
        drop(wb);
        assert_eq!(a.snapshot().bytes, 0);
        assert_eq!(b.snapshot().bytes, 0);
    }
}
