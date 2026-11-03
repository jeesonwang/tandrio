//! Metadata ownership for the original Tokio diagnostic collectors.
//!
//! Payloads must separately carry their actual source owners. The fixed layout
//! below follows locked Tokio 1.53.1 (normal, non-loom build): oneshot Inner and
//! watch Shared. The workspace's Tokio features use std RwLock, not parking_lot.

use std::cell::UnsafeCell;
use std::future::Future;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, RwLock, Weak};
use std::task::{Context, Poll, Waker};

use protocol::{BudgetExceeded, ContentBudget, ContentReservation, ContentWorkspace};
use tokio::sync::{oneshot, watch, Notify};

struct OneshotAllocation<T> {
    _state: AtomicUsize,
    _value: UnsafeCell<Option<T>>,
    _tx: UnsafeCell<MaybeUninit<Waker>>,
    _rx: UnsafeCell<MaybeUninit<Waker>>,
}
struct WatchAllocation<T> {
    _value: RwLock<T>,
    _state: AtomicUsize,
    _receivers: AtomicUsize,
    _senders: AtomicUsize,
    _notify_receivers: [Notify; 8],
    _notify_senders: Notify,
}
struct Funding {
    budget: Option<Arc<ContentBudget>>,
    workspace: Weak<ContentWorkspace>,
    // Last field: channel values/handles are dropped before this shared guard.
    _storage: Option<ContentReservation>,
}

/// Rust 1.88 uses a lazily allocated pal::Mutex containing pthread_mutex_t on
/// Darwin. Tokio Notify owns one such mutex. Linux uses its inline futex lock.
fn notify_mutex_heap_bytes() -> usize {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    ))]
    {
        std::mem::size_of::<libc::pthread_mutex_t>()
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    )))]
    {
        0
    }
}
pub fn diagnostic_mutex_heap_metadata_bytes() -> usize {
    notify_mutex_heap_bytes()
}
fn arc_bytes<T>() -> usize {
    std::mem::size_of::<T>() + 2 * std::mem::size_of::<usize>()
}

pub fn diagnostic_oneshot_metadata_bytes<T>() -> usize {
    arc_bytes::<OneshotAllocation<T>>() + arc_bytes::<Funding>()
}
pub fn diagnostic_raw_watch_metadata_bytes<T>() -> usize {
    arc_bytes::<WatchAllocation<T>>() + 9 * notify_mutex_heap_bytes()
}
pub fn diagnostic_watch_metadata_bytes<T>() -> usize {
    diagnostic_raw_watch_metadata_bytes::<T>() + arc_bytes::<Funding>()
}

fn reserve(
    budget: Option<&Arc<ContentBudget>>,
    workspace: Option<&Arc<ContentWorkspace>>,
    bytes: usize,
) -> Result<Option<ContentReservation>, BudgetExceeded> {
    match budget {
        Some(budget) => {
            if let Some(workspace) = workspace {
                if !workspace.belongs_to(budget) {
                    let state = budget.snapshot();
                    return Err(BudgetExceeded {
                        requested_items: 0,
                        requested_bytes: bytes,
                        items: state.items,
                        bytes: state.bytes,
                        max_items: state.max_items,
                        max_bytes: state.max_bytes,
                    });
                }
                workspace.take(0, bytes).map(Some)
            } else {
                budget.try_reserve(0, bytes).map(Some)
            }
        }
        None => workspace
            .map(|workspace| workspace.take(0, bytes))
            .transpose(),
    }
}
fn funding(
    budget: Option<&Arc<ContentBudget>>,
    workspace: Option<&Arc<ContentWorkspace>>,
    bytes: usize,
) -> Result<Arc<Funding>, BudgetExceeded> {
    let storage = reserve(budget, workspace, bytes)?;
    Ok(Arc::new(Funding {
        budget: budget
            .cloned()
            .or_else(|| storage.as_ref().map(ContentReservation::budget).cloned()),
        workspace: workspace.map_or_else(Weak::new, Arc::downgrade),
        _storage: storage,
    }))
}

pub struct DiagnosticSender<T> {
    sender: oneshot::Sender<T>,
    _funding: Arc<Funding>,
}
pub struct DiagnosticReceiver<T> {
    receiver: oneshot::Receiver<T>,
    _funding: Arc<Funding>,
}
pub fn diagnostic_channel<T>(
    budget: Option<&Arc<ContentBudget>>,
    workspace: Option<&Arc<ContentWorkspace>>,
) -> Result<(DiagnosticSender<T>, DiagnosticReceiver<T>), BudgetExceeded> {
    let funding = funding(budget, workspace, diagnostic_oneshot_metadata_bytes::<T>())?;
    let (sender, receiver) = oneshot::channel();
    Ok((
        DiagnosticSender {
            sender,
            _funding: funding.clone(),
        },
        DiagnosticReceiver {
            receiver,
            _funding: funding,
        },
    ))
}
impl<T> DiagnosticSender<T> {
    pub fn send(self, value: T) -> Result<(), T> {
        self.sender.send(value)
    }
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
}
impl<T> DiagnosticReceiver<T> {
    pub fn close(&mut self) {
        self.receiver.close();
    }
    pub fn try_recv(&mut self) -> Result<T, oneshot::error::TryRecvError> {
        self.receiver.try_recv()
    }
}
impl<T> Future for DiagnosticReceiver<T> {
    type Output = Result<T, oneshot::error::RecvError>;
    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().receiver).poll(context)
    }
}

pub struct DiagnosticWatchSender<T> {
    sender: watch::Sender<T>,
    funding: Arc<Funding>,
}
pub struct DiagnosticWatchReceiver<T> {
    receiver: watch::Receiver<T>,
    funding: Arc<Funding>,
    // Each additional active subscriber can race a Notify mutex's first lazy
    // initialization. Its original caller admits one speculative pal box.
    _initializer: Option<ContentReservation>,
}
/// External read-only observation: no new notification waiter or implicit ACK.
pub struct DiagnosticWatchProbe<T> {
    receiver: watch::Receiver<T>,
    _funding: Arc<Funding>,
}
pub fn diagnostic_watch<T>(
    value: T,
    budget: Option<&Arc<ContentBudget>>,
    workspace: Option<&Arc<ContentWorkspace>>,
) -> Result<(DiagnosticWatchSender<T>, DiagnosticWatchReceiver<T>), BudgetExceeded> {
    let funding = funding(budget, workspace, diagnostic_watch_metadata_bytes::<T>())?;
    let (sender, receiver) = watch::channel(value);
    Ok((
        DiagnosticWatchSender {
            sender,
            funding: funding.clone(),
        },
        DiagnosticWatchReceiver {
            receiver,
            funding,
            _initializer: None,
        },
    ))
}
impl<T> Clone for DiagnosticWatchSender<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            funding: self.funding.clone(),
        }
    }
}
impl<T> DiagnosticWatchSender<T> {
    pub fn send_modify(&self, update: impl FnOnce(&mut T)) {
        self.sender.send_modify(update);
    }
    pub fn borrow(&self) -> watch::Ref<'_, T> {
        self.sender.borrow()
    }
}
impl<T> DiagnosticWatchReceiver<T> {
    pub fn try_clone(&self) -> Result<Self, BudgetExceeded> {
        let workspace = self.funding.workspace.upgrade();
        let initializer = reserve(
            self.funding.budget.as_ref(),
            workspace.as_ref(),
            notify_mutex_heap_bytes(),
        )?;
        Ok(Self {
            receiver: self.receiver.clone(),
            funding: self.funding.clone(),
            _initializer: initializer,
        })
    }
    pub fn borrow(&self) -> watch::Ref<'_, T> {
        self.receiver.borrow()
    }
    pub fn borrow_and_update(&mut self) -> watch::Ref<'_, T> {
        self.receiver.borrow_and_update()
    }
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.receiver.changed().await
    }
    pub fn probe(&self) -> DiagnosticWatchProbe<T> {
        DiagnosticWatchProbe {
            receiver: self.receiver.clone(),
            _funding: self.funding.clone(),
        }
    }
}
impl<T> DiagnosticWatchProbe<T> {
    pub fn borrow(&self) -> watch::Ref<'_, T> {
        self.receiver.borrow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oneshot_metadata_survives_the_actual_remaining_endpoint() {
        let budget = ContentBudget::new(8, 4096);
        let (sender, receiver) = diagnostic_channel::<u32>(Some(&budget), None).unwrap();
        drop(receiver);
        assert!(budget.snapshot().bytes > 0);
        assert_eq!(sender.send(7), Err(7));
        assert_eq!(budget.snapshot().bytes, 0);
        let (sender, receiver) = diagnostic_channel::<u32>(Some(&budget), None).unwrap();
        sender.send(8).unwrap();
        assert!(budget.snapshot().bytes > 0);
        assert_eq!(receiver.await.unwrap(), 8);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn read_only_watch_keeps_the_original_value_and_collector_until_last_drop() {
        let budget = ContentBudget::new(8, 8192);
        let original = crate::PreparedDiagnostic::prepare(Some(&budget))
            .unwrap()
            .static_error("original watch source");
        let (sender, receiver) = diagnostic_watch(Some(original), Some(&budget), None).unwrap();
        let probe = receiver.probe();
        drop(sender);
        drop(receiver);
        assert_eq!(
            probe.borrow().as_ref().unwrap().text(),
            Some("original watch source")
        );
        assert!(budget.snapshot().bytes > 0);
        drop(probe);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }

    #[test]
    fn explicit_workspace_is_not_a_free_native_none_path() {
        let budget = ContentBudget::new(8, 4096);
        let workspace =
            ContentWorkspace::reserve(&budget, diagnostic_oneshot_metadata_bytes::<u32>()).unwrap();
        let (sender, receiver) = diagnostic_channel::<u32>(None, Some(&workspace)).unwrap();
        drop(workspace);
        assert!(budget.snapshot().bytes > 0);
        drop((sender, receiver));
        assert_eq!(budget.snapshot().bytes, 0);
    }
}
