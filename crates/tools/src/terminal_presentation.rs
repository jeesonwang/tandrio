//! A client terminal remains owned until its reference has a real writer receipt.
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, RwLock,
};

use protocol::ContentReservation;
use tokio::sync::{watch, Notify};

use crate::BackendError;

struct WatchAllocation<T> {
    _value: RwLock<T>,
    _state: AtomicUsize,
    _receivers: AtomicUsize,
    _senders: AtomicUsize,
    _notify_receivers: [Notify; 8],
    _notify_senders: Notify,
}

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

fn arc_bytes<T>() -> usize {
    std::mem::size_of::<T>() + 2 * std::mem::size_of::<usize>()
}

fn diagnostic_raw_watch_metadata_bytes<T>() -> usize {
    arc_bytes::<WatchAllocation<T>>() + 9 * notify_mutex_heap_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalPresentationStatus {
    Written,
    Discarded,
}

#[derive(Clone)]
pub struct TerminalPresentationAck {
    sender: watch::Sender<Option<TerminalPresentationStatus>>,
    gate: Option<Arc<ReferenceGate>>,
    _hold: Option<Arc<ContentReservation>>,
}

#[derive(Clone)]
pub struct TerminalPresentation {
    receiver: watch::Receiver<Option<TerminalPresentationStatus>>,
    gate: Option<Arc<ReferenceGate>>,
    _hold: Option<Arc<ContentReservation>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ReferenceState {
    closing: bool,
    pending: usize,
    unconfirmed: bool,
}

struct ReferenceGate {
    state: watch::Sender<ReferenceState>,
    // This reservation pays for both watch channels and gate allocation, and
    // remains owned as long as any outstanding token can reach the gate.
    hold: Option<Arc<ContentReservation>>,
}

struct ReferenceToken {
    gate: Arc<ReferenceGate>,
    settled: AtomicBool,
    // A token's credit is held until its final physical owner drops it.
    _hold: ContentReservation,
}

/// A separately prepaid physical-write acknowledgement for one additional
/// publication of a client terminal reference.
#[derive(Clone)]
pub struct TerminalReferenceAck(Arc<ReferenceToken>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReferenceError {
    Closing,
    Unfunded,
    Capacity,
}

/// Allocation bound used before creating an initial presentation channel.
pub fn terminal_presentation_metadata_bytes() -> usize {
    diagnostic_raw_watch_metadata_bytes::<Option<TerminalPresentationStatus>>()
        .saturating_add(diagnostic_raw_watch_metadata_bytes::<ReferenceState>())
        .saturating_add(std::mem::size_of::<ReferenceGate>())
        .saturating_add(std::mem::size_of::<ContentReservation>())
        .saturating_add(4 * std::mem::size_of::<usize>())
}

/// Independently owned metadata for a single added physical reference.
pub fn terminal_reference_metadata_bytes() -> usize {
    std::mem::size_of::<ReferenceToken>().saturating_add(2 * std::mem::size_of::<usize>())
}

impl ReferenceToken {
    fn retire(&self, unconfirmed: bool) {
        if self.settled.swap(true, Ordering::AcqRel) {
            return;
        }
        self.gate.state.send_modify(|state| {
            state.pending = state.pending.saturating_sub(1);
            state.unconfirmed |= unconfirmed;
        });
    }
}

impl Drop for ReferenceToken {
    fn drop(&mut self) {
        // A vanished receipt is not evidence of a physical discard.
        self.retire(true);
    }
}

impl TerminalReferenceAck {
    /// Call only once the exact admitted frame is physically Written or
    /// explicitly Discarded; duplicate calls are harmless.
    pub fn confirm(&self, _status: TerminalPresentationStatus) {
        self.0.retire(false);
    }
}

impl std::fmt::Debug for TerminalPresentationAck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalPresentationAck")
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for TerminalPresentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalPresentation")
            .finish_non_exhaustive()
    }
}

impl TerminalPresentation {
    pub fn channel(hold: Option<ContentReservation>) -> (TerminalPresentationAck, Self) {
        let (sender, receiver) = watch::channel(None);
        let hold = hold.map(Arc::new);
        (
            TerminalPresentationAck {
                sender,
                gate: None,
                _hold: hold.clone(),
            },
            Self {
                receiver,
                gate: None,
                _hold: hold,
            },
        )
    }

    /// Unlike the legacy one-shot channel, a gated channel funds and permits
    /// independently acknowledged later references. Reject an underfunded
    /// owner before allocating either channel or shared gate.
    pub fn gated_channel(
        hold: ContentReservation,
    ) -> Result<(TerminalPresentationAck, Self), TerminalReferenceError> {
        if hold.bytes() < terminal_presentation_metadata_bytes() {
            return Err(TerminalReferenceError::Unfunded);
        }
        let (sender, receiver) = watch::channel(None);
        let (gate_state, _) = watch::channel(ReferenceState::default());
        let hold = Arc::new(hold);
        let gate = Arc::new(ReferenceGate {
            state: gate_state,
            hold: Some(hold.clone()),
        });
        Ok((
            TerminalPresentationAck {
                sender,
                gate: Some(gate.clone()),
                _hold: Some(hold.clone()),
            },
            Self {
                receiver,
                gate: Some(gate),
                _hold: Some(hold),
            },
        ))
    }

    /// A dropped producer is unconfirmed, never a successful write.
    pub async fn settled(&self) -> Option<TerminalPresentationStatus> {
        let mut receiver = self.receiver.clone();
        loop {
            if let Some(status) = *receiver.borrow_and_update() {
                return Some(status);
            }
            if receiver.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Stop admitting new references immediately, even if no waiter is polled.
    /// This is idempotent and must precede any competing release branch.
    pub fn close_admission(&self) {
        if let Some(gate) = &self.gate {
            gate.state.send_if_modified(|state| {
                if state.closing {
                    false
                } else {
                    state.closing = true;
                    true
                }
            });
        }
    }

    /// Close admission, then wait for the original and every admitted
    /// additional reference. Losing a receipt is unconfirmed, rather than a
    /// successful physical retirement.
    pub async fn close_and_settled(&self) -> Option<TerminalPresentationStatus> {
        self.close_admission();
        let Some(gate) = &self.gate else {
            return self.settled().await;
        };
        let initial = self.settled().await?;
        let mut receiver = gate.state.subscribe();
        loop {
            let state = *receiver.borrow_and_update();
            if state.unconfirmed {
                return None;
            }
            if state.pending == 0 {
                return Some(initial);
            }
            if receiver.changed().await.is_err() {
                return None;
            }
        }
    }
}

impl TerminalPresentationAck {
    pub fn confirm(&self, status: TerminalPresentationStatus) {
        self.sender.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(status);
                true
            }
        });
    }

    /// Reserve before registering a separate reference. The returned token
    /// follows the exact frame until it has a real physical disposition.
    pub fn try_admit_reference(&self) -> Result<TerminalReferenceAck, TerminalReferenceError> {
        let gate = self.gate.as_ref().ok_or(TerminalReferenceError::Unfunded)?;
        let hold = gate.hold.as_ref().ok_or(TerminalReferenceError::Unfunded)?;
        let reservation = hold
            .budget()
            .try_reserve(0, terminal_reference_metadata_bytes())
            .map_err(|_| TerminalReferenceError::Capacity)?;
        let mut accepted = false;
        gate.state.send_if_modified(|state| {
            if state.closing || state.pending == usize::MAX {
                return false;
            }
            state.pending += 1;
            accepted = true;
            true
        });
        if !accepted {
            return Err(TerminalReferenceError::Closing);
        }
        Ok(TerminalReferenceAck(Arc::new(ReferenceToken {
            gate: gate.clone(),
            settled: AtomicBool::new(false),
            _hold: reservation,
        })))
    }
}

pub trait TerminalObserver: Send + Sync {
    /// Enqueue a reference and return its independent physical-write receipt.
    fn created(&self, terminal_id: &str) -> Result<TerminalPresentation, Box<BackendError>>;
}

#[cfg(test)]
mod reference_gate_tests {
    use super::*;
    use protocol::ContentBudget;
    use std::time::Duration;

    fn funded() -> (
        Arc<ContentBudget>,
        TerminalPresentationAck,
        TerminalPresentation,
    ) {
        let budget = ContentBudget::new(8, 1024 * 1024);
        let hold = budget
            .try_reserve(0, terminal_presentation_metadata_bytes())
            .unwrap();
        let (ack, presentation) = TerminalPresentation::gated_channel(hold).unwrap();
        (budget, ack, presentation)
    }

    #[tokio::test]
    async fn closing_rejects_new_references_and_waits_for_all_physical_results() {
        let (budget, initial, presentation) = funded();
        let a = initial.try_admit_reference().unwrap();
        let b = initial.try_admit_reference().unwrap();
        initial.confirm(TerminalPresentationStatus::Written);
        let mut close = Box::pin(presentation.close_and_settled());
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut close)
            .await
            .is_err());
        assert!(initial.try_admit_reference().is_err());
        a.confirm(TerminalPresentationStatus::Written);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut close)
            .await
            .is_err());
        b.confirm(TerminalPresentationStatus::Discarded);
        assert_eq!(close.await, Some(TerminalPresentationStatus::Written));
        drop((a, b, initial, presentation));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn losing_last_reference_ack_is_unconfirmed_not_discarded() {
        let (_budget, initial, presentation) = funded();
        let reference = initial.try_admit_reference().unwrap();
        let clone = reference.clone();
        initial.confirm(TerminalPresentationStatus::Written);
        drop(reference);
        let mut close = Box::pin(presentation.close_and_settled());
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut close)
            .await
            .is_err());
        drop(clone);
        assert_eq!(close.await, None);
    }

    #[tokio::test]
    async fn duplicate_confirmation_does_not_retire_a_different_reference() {
        let (_budget, initial, presentation) = funded();
        let a = initial.try_admit_reference().unwrap();
        let b = initial.try_admit_reference().unwrap();
        let same = a.clone();
        initial.confirm(TerminalPresentationStatus::Written);
        a.confirm(TerminalPresentationStatus::Written);
        same.confirm(TerminalPresentationStatus::Discarded);
        let mut close = Box::pin(presentation.close_and_settled());
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut close)
            .await
            .is_err());
        b.confirm(TerminalPresentationStatus::Written);
        assert_eq!(close.await, Some(TerminalPresentationStatus::Written));
    }

    #[tokio::test]
    async fn cancelled_close_keeps_gate_closed() {
        let (_budget, initial, presentation) = funded();
        let extra = initial.try_admit_reference().unwrap();
        initial.confirm(TerminalPresentationStatus::Written);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), presentation.close_and_settled())
                .await
                .is_err()
        );
        assert!(initial.try_admit_reference().is_err());
        extra.confirm(TerminalPresentationStatus::Written);
        assert_eq!(
            presentation.close_and_settled().await,
            Some(TerminalPresentationStatus::Written)
        );
    }

    #[test]
    fn references_require_prepaid_credit_and_release_it_after_owner_drop() {
        let base = terminal_presentation_metadata_bytes();
        let each = terminal_reference_metadata_bytes();
        let budget = ContentBudget::new(8, base + each);
        let hold = budget.try_reserve(0, base).unwrap();
        let (initial, presentation) = TerminalPresentation::gated_channel(hold).unwrap();
        let reference = initial.try_admit_reference().unwrap();
        let before = budget.snapshot().bytes;
        assert!(initial.try_admit_reference().is_err());
        assert_eq!(budget.snapshot().bytes, before);
        reference.confirm(TerminalPresentationStatus::Discarded);
        assert_eq!(budget.snapshot().bytes, before);
        drop(reference);
        assert_eq!(budget.snapshot().bytes, base);
        drop((initial, presentation));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn underfunded_and_legacy_channels_cannot_admit_extra_references() {
        let bytes = terminal_presentation_metadata_bytes();
        let budget = ContentBudget::new(1, bytes);
        let short = budget.try_reserve(0, bytes - 1).unwrap();
        assert!(matches!(
            TerminalPresentation::gated_channel(short),
            Err(TerminalReferenceError::Unfunded)
        ));
        assert_eq!(budget.snapshot().bytes, 0);
        let (ack, _presentation) = TerminalPresentation::channel(None);
        assert!(matches!(
            ack.try_admit_reference(),
            Err(TerminalReferenceError::Unfunded)
        ));
    }

    #[test]
    fn token_keeps_the_gate_paid_until_its_final_owner_retires() {
        let (budget, initial, presentation) = funded();
        let reference = initial.try_admit_reference().unwrap();
        let paid = budget.snapshot().bytes;
        drop((initial, presentation));
        assert_eq!(budget.snapshot().bytes, paid);
        drop(reference);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn later_references_do_not_keep_a_lost_initial_receipt_confirmed() {
        let (_budget, initial, presentation) = funded();
        let extra = initial.try_admit_reference().unwrap();
        drop(initial);
        extra.confirm(TerminalPresentationStatus::Written);
        assert_eq!(presentation.close_and_settled().await, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_close_cannot_lose_an_admitted_reference() {
        for _ in 0..32 {
            let (budget, initial, presentation) = funded();
            initial.confirm(TerminalPresentationStatus::Written);
            let barrier = Arc::new(tokio::sync::Barrier::new(9));
            let mut tasks = Vec::new();
            for _ in 0..8 {
                let barrier = barrier.clone();
                let initial = initial.clone();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    initial.try_admit_reference()
                }));
            }
            let close_barrier = barrier.clone();
            let close_presentation = presentation.clone();
            let close = tokio::spawn(async move {
                close_barrier.wait().await;
                close_presentation.close_and_settled().await
            });
            for task in tasks {
                if let Ok(reference) = task.await.unwrap() {
                    reference.confirm(TerminalPresentationStatus::Written);
                }
            }
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), close)
                    .await
                    .unwrap()
                    .unwrap(),
                Some(TerminalPresentationStatus::Written)
            );
            assert!(matches!(
                initial.try_admit_reference(),
                Err(TerminalReferenceError::Closing)
            ));
            drop((initial, presentation));
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }
}
