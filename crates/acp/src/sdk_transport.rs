//! Outbound admission, write tickets, and the SDK budget hook.
//!
//! The hook is neutral: it does not embed the 512 MiB content quota. Task 9
//! injects that quota through the same admit and rollback path.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
#[cfg(any(test, feature = "test-support"))]
use std::task::Waker;
use std::task::{Context, Poll};
use std::time::Duration;

use agent_client_protocol::{
    AdmitKind, FlushAccount, SharedBudgetHook, TransportBudgetHook, TransportTermination,
};
use futures::io::AsyncWrite;
use protocol::{ContentBudget, ContentReservation};

use crate::error::{AcpResult, ProtocolError};

/// One admitted outbound message, confirmed when its frame is flushed.
///
/// Notification tickets follow send order. A flushed batch confirms every
/// response ticket whose JSON-RPC id is in that frame, including several null
/// ids. The id is not a wire field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WriteTicket {
    /// Monotonic id assigned when the payload is admitted.
    pub id: u64,
}

/// SDK-internal queue and dispatch counts. Not the outer writer buffer.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportBudgetSnapshot {
    /// Messages sitting in an SDK queue or batch aggregate.
    pub internal_queued_items: usize,
    /// Bytes sitting in an SDK queue or batch aggregate.
    pub internal_queued_bytes: usize,
    /// Handler dispatches currently running inside the SDK.
    pub active_dispatches: usize,
    /// Tickets whose frames have been flushed.
    pub written_tickets: Vec<WriteTicket>,
    /// Bytes the outer writer accepted since the gate was last paused.
    pub wrapper_accepted_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiptKind {
    Legacy,
    SdkResponse,
    Exact,
}

struct Pending {
    receipt: ReceiptKind,
    raw_conflict: bool,
    outbox: u64,
    token: u64,
    bytes: usize,
    ticket: WriteTicket,
}

/// Accurate outcome for one outbound ticket. Termination is not a flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteReceipt {
    Written,
    TransportEnded(TransportTermination),
}

// An id can be reused before its previous response has been flushed.
// Keep both facts under one key without treating admission as a write.
#[derive(Default)]
struct ResponseHistory {
    admitted: Option<WriteTicket>,
    flushed: Option<u64>,
}

struct State {
    termination: Option<TransportTermination>,
    limit_bytes: usize,
    #[cfg(any(test, feature = "test-support"))]
    queued_items: usize,
    queued_bytes: usize,
    #[cfg(any(test, feature = "test-support"))]
    active_dispatches: usize,
    next_token: u64,
    next_outbox: u64,
    next_ticket: u64,
    next_flush: u64,
    notifications: VecDeque<Pending>,
    requests: VecDeque<Pending>,
    // One queue per id. Null and duplicate ids would overwrite a map entry and
    // drop the previous admission without releasing its bytes.
    responses: HashMap<String, VecDeque<Pending>>,
    others: VecDeque<Pending>,
    tokens: HashMap<u64, AdmitKind>,
    #[cfg(any(test, feature = "test-support"))]
    written: Vec<WriteTicket>,
    flush_of: HashMap<u64, u64>,
    response_history: HashMap<String, ResponseHistory>,
    last_notification: Option<WriteTicket>,
    content: Option<Arc<ContentBudget>>,
    next_raw: u64,
    raw_holds: HashMap<u64, ContentReservation>,
}

struct ControlInner {
    state: Mutex<State>,
    #[cfg(any(test, feature = "test-support"))]
    paused: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    accepted: AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    waker: Mutex<Option<Waker>>,
    flushed: tokio::sync::Notify,
    progress_epoch: AtomicU64,
    progress: tokio::sync::Notify,
    #[cfg(any(test, feature = "test-support"))]
    ready: tokio::sync::Notify,
    #[cfg(any(test, feature = "test-support"))]
    resume: tokio::sync::Notify,
}

/// Pause gate, ticket map, and budget hook shared with the locked SDK.
///
/// A physical transport termination is final for this control. Create a new
/// control for another connection rather than reusing a terminated one.
#[derive(Clone)]
pub struct SdkTransportControl {
    inner: Arc<ControlInner>,
}

/// The blocking stdio worker may outlive the async writer. Do not keep the
/// transport alive solely to report progress from that worker.
#[derive(Clone)]
pub(crate) struct PhysicalProgress(Weak<ControlInner>);

impl PhysicalProgress {
    pub(crate) fn report(&self) {
        if let Some(inner) = self.0.upgrade() {
            inner.note_physical_progress();
        }
    }
}

impl ControlInner {
    fn settle_notification(&self, outbox: u64, token: u64) -> bool {
        let mut state = self.state.lock().expect("transport budget");
        let Some(index) = state.notifications.iter().position(|p| {
            p.receipt == ReceiptKind::Exact && p.outbox == outbox && p.token == token
        }) else {
            return false;
        };
        let pending = state
            .notifications
            .remove(index)
            .expect("located notification");
        let flush = state.next_flush;
        state.next_flush += 1;
        finish_pending(&mut state, pending, flush);
        drop(state);
        self.flushed.notify_waiters();
        true
    }

    fn settle_response_frame(
        &self,
        outbox: u64,
        tokens: &[u64],
    ) -> Result<(), agent_client_protocol::Error> {
        let mut state = self.state.lock().expect("transport budget");
        let invalid = || {
            agent_client_protocol::Error::internal_error()
                .data("response frame does not own its exact admissions")
        };
        if tokens.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(invalid());
        }
        for token in tokens {
            let Some(kind) = state.tokens.get(token) else {
                // A sender can cancel its admission while the sink is pending.
                continue;
            };
            let AdmitKind::Response(id) = kind else {
                return Err(invalid());
            };
            if !state.responses.get(id).is_some_and(|queue| {
                queue.iter().any(|p| {
                    p.receipt == ReceiptKind::Exact && p.outbox == outbox && p.token == *token
                })
            }) {
                return Err(invalid());
            }
        }
        let flush = state.next_flush;
        state.next_flush += 1;
        for token in tokens {
            let Some(AdmitKind::Response(id)) = state.tokens.remove(token) else {
                continue;
            };
            let pending =
                take_response(&mut state.responses, &id, *token).expect("validated response owner");
            state.response_history.entry(id).or_default().flushed = Some(flush);
            finish_pending(&mut state, pending, flush);
        }
        drop(state);
        self.flushed.notify_waiters();
        Ok(())
    }

    fn claim_raw_responses(&self, outbox: u64, keys: &mut [String]) -> Vec<u64> {
        keys.sort_unstable();
        let mut state = self.state.lock().expect("transport budget");
        let mut tokens = Vec::new();
        for (index, id) in keys.iter().enumerate() {
            let repeated_before = index > 0 && keys[index - 1] == *id;
            if repeated_before || keys.get(index + 1) == Some(id) {
                continue;
            }
            if let Some(queue) = state.responses.get_mut(id) {
                let mut candidates = queue.iter_mut().filter(|pending| {
                    pending.outbox == outbox && pending.receipt == ReceiptKind::Legacy
                });
                let Some(pending) = candidates.next() else {
                    continue;
                };
                if !pending.raw_conflict && candidates.next().is_none() {
                    // Neither a second raw writer nor the existing SDK
                    // fallback may consume this slot during physical flush.
                    pending.receipt = ReceiptKind::Exact;
                    tokens.push(pending.token);
                }
            }
        }
        tokens
    }

    fn settle_account(
        &self,
        outbox: u64,
        account: &FlushAccount,
        written: bool,
        response: ReceiptKind,
    ) -> Vec<u64> {
        let mut state = self.state.lock().expect("transport budget");
        let flush = written.then(|| {
            let flush = state.next_flush;
            state.next_flush += 1;
            flush
        });
        let mut settled = Vec::new();
        let mut settle = |state: &mut State, pending: Option<Pending>| {
            if let Some(pending) = pending {
                if outbox != 0 {
                    settled.push(pending.token);
                }
                if let Some(flush) = flush {
                    finish_pending(state, pending, flush);
                } else {
                    release_pending(state, &pending);
                }
            }
        };
        for _ in 0..account.notifications {
            let pending = take_legacy(&mut state.notifications, outbox);
            settle(&mut state, pending);
        }
        for _ in 0..account.requests {
            let pending = take_legacy(&mut state.requests, outbox);
            settle(&mut state, pending);
        }
        for id in &account.responses {
            let token = state.responses.get(id).and_then(|queue| {
                queue
                    .iter()
                    .find(|pending| pending.outbox == outbox && pending.receipt == response)
                    .map(|pending| pending.token)
            });
            if let Some(pending) =
                token.and_then(|token| take_response(&mut state.responses, id, token))
            {
                if let Some(flush) = flush {
                    state
                        .response_history
                        .entry(id.clone())
                        .or_default()
                        .flushed = Some(flush);
                }
                settle(&mut state, Some(pending));
            }
        }
        for _ in 0..account.others {
            let pending = take_legacy(&mut state.others, outbox);
            settle(&mut state, pending);
        }
        drop(state);
        if written {
            self.flushed.notify_waiters();
        }
        settled
    }

    fn note_physical_progress(&self) {
        self.progress_epoch.fetch_add(1, Ordering::AcqRel);
        // A custom waker must not unwind through the blocking IO worker.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.progress.notify_waiters();
        }));
    }
}

impl SdkTransportControl {
    /// Admit at most `limit_bytes` of SDK-internal outbound payload.
    #[must_use]
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            inner: Arc::new(ControlInner {
                state: Mutex::new(State {
                    termination: None,
                    limit_bytes,
                    #[cfg(any(test, feature = "test-support"))]
                    queued_items: 0,
                    queued_bytes: 0,
                    #[cfg(any(test, feature = "test-support"))]
                    active_dispatches: 0,
                    next_token: 1,
                    next_outbox: 1,
                    next_ticket: 1,
                    next_flush: 1,
                    notifications: VecDeque::new(),
                    requests: VecDeque::new(),
                    responses: HashMap::new(),
                    others: VecDeque::new(),
                    tokens: HashMap::new(),
                    #[cfg(any(test, feature = "test-support"))]
                    written: Vec::new(),
                    flush_of: HashMap::new(),
                    response_history: HashMap::new(),
                    last_notification: None,
                    content: None,
                    next_raw: 1,
                    raw_holds: HashMap::new(),
                }),
                #[cfg(any(test, feature = "test-support"))]
                paused: AtomicBool::new(false),
                #[cfg(any(test, feature = "test-support"))]
                accepted: AtomicUsize::new(0),
                #[cfg(any(test, feature = "test-support"))]
                waker: Mutex::new(None),
                flushed: tokio::sync::Notify::new(),
                progress_epoch: AtomicU64::new(0),
                progress: tokio::sync::Notify::new(),
                #[cfg(any(test, feature = "test-support"))]
                ready: tokio::sync::Notify::new(),
                #[cfg(any(test, feature = "test-support"))]
                resume: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Count SDK queue bytes against the connection content budget until flush or discard.
    pub fn bind_content_budget(&self, budget: Arc<ContentBudget>) {
        self.inner.state.lock().expect("transport budget").content = Some(budget);
    }

    pub(crate) fn charge_raw(&self, bytes: usize) -> Result<u64, agent_client_protocol::Error> {
        let mut state = self.inner.state.lock().expect("transport budget");
        charge_raw_state(&mut state, bytes)
    }

    pub(crate) fn release_raw(&self, token: u64) {
        let mut state = self.inner.state.lock().expect("transport budget");
        release_raw_state(&mut state, token);
    }

    /// Hook installed on the agent connection and the physical byte stream.
    #[must_use]
    pub fn hook(&self) -> SharedBudgetHook {
        self.inner.clone()
    }

    /// Hold the physical writer. Bytes accepted before this call are cleared
    /// from [`TransportBudgetSnapshot::wrapper_accepted_bytes`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn pause_writer(&self) {
        self.inner.accepted.store(0, Ordering::SeqCst);
        self.inner.paused.store(true, Ordering::SeqCst);
    }

    /// Let the physical writer accept bytes and unblock a paused handler.
    #[cfg(any(test, feature = "test-support"))]
    pub fn resume_writer(&self) {
        self.inner.paused.store(false, Ordering::SeqCst);
        if let Some(waker) = self.inner.waker.lock().expect("writer waker").take() {
            waker.wake();
        }
        self.inner.resume.notify_one();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::SeqCst)
    }

    pub(crate) fn internal_queued_bytes(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("transport budget")
            .queued_bytes
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn snapshot(&self) -> TransportBudgetSnapshot {
        let state = self.inner.state.lock().expect("transport budget");
        TransportBudgetSnapshot {
            internal_queued_items: state.queued_items,
            internal_queued_bytes: state.queued_bytes,
            active_dispatches: state.active_dispatches,
            written_tickets: state.written.clone(),
            wrapper_accepted_bytes: self.inner.accepted.load(Ordering::SeqCst),
        }
    }

    /// Wait until `ticket` has been flushed. Does not wait for earlier frames
    /// that are not part of this ticket.
    pub async fn written(&self, ticket: WriteTicket) -> AcpResult<()> {
        let timeout = Duration::from_secs(10);
        let mut progress = self.inner.progress_epoch.load(Ordering::Acquire);
        let timer = tokio::time::sleep(timeout);
        tokio::pin!(timer);
        loop {
            // Register before checking the epoch to avoid losing a write that
            // races creation of the notification future.
            let changed = self.inner.progress.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let current = self.inner.progress_epoch.load(Ordering::Acquire);
            if current != progress {
                progress = current;
                timer.as_mut().reset(tokio::time::Instant::now() + timeout);
            }
            tokio::select! {
                receipt = self.wait_receipt(ticket) => return match receipt {
                    WriteReceipt::Written => Ok(()),
                    WriteReceipt::TransportEnded(_) => Err(ProtocolError::internal("transport ended before the ticket was flushed")),
                },
                _ = &mut changed => {},
                _ = &mut timer => {
                    let current = self.inner.progress_epoch.load(Ordering::Acquire);
                    if current == progress {
                        return Err(ProtocolError::internal("write barrier timed out before the ticket was flushed"));
                    }
                    progress = current;
                    timer.as_mut().reset(tokio::time::Instant::now() + timeout);
                }
            }
        }
    }

    /// Wait without an artificial deadline; owned receipts survive caller timeouts.
    pub async fn wait_receipt(&self, ticket: WriteTicket) -> WriteReceipt {
        loop {
            let notified = self.inner.flushed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_written(ticket) {
                return WriteReceipt::Written;
            }
            if let Some(reason) = self.termination() {
                return WriteReceipt::TransportEnded(reason);
            }
            notified.await;
        }
    }

    pub async fn wait_termination(&self) -> TransportTermination {
        loop {
            let changed = self.inner.flushed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(reason) = self.termination() {
                return reason;
            }
            changed.await;
        }
    }

    pub fn termination(&self) -> Option<TransportTermination> {
        self.inner
            .state
            .lock()
            .expect("transport budget")
            .termination
    }

    /// Reserve an id from the same counter the SDK uses when it mints one.
    pub(crate) fn reserve_ticket(&self) -> AcpResult<WriteTicket> {
        let mut state = self.inner.state.lock().expect("transport budget");
        if state.termination.is_some() {
            return Err(ProtocolError::internal(
                "transport ended before reservation",
            ));
        }
        let ticket = WriteTicket {
            id: state.next_ticket,
        };
        state.next_ticket = state.next_ticket.saturating_add(1);
        Ok(ticket)
    }

    pub(crate) fn register_outbox(&self) -> u64 {
        let mut state = self.inner.state.lock().expect("transport budget");
        let outbox = state.next_outbox;
        state.next_outbox = outbox.checked_add(1).expect("outbox identity exhausted");
        outbox
    }

    /// Admit with a pre-reserved ticket. `None` mints the next id.
    pub(crate) fn admit_with_ticket(
        &self,
        kind: AdmitKind,
        bytes: usize,
        reserved: Option<WriteTicket>,
        receipt: ReceiptKind,
        outbox: u64,
    ) -> Result<(u64, WriteTicket), agent_client_protocol::Error> {
        let mut state = self.inner.state.lock().expect("transport budget");
        admit_state(&mut state, kind, bytes, reserved, receipt, outbox)
    }

    /// Roll back one admission belonging to this outbox.
    pub(crate) fn rollback_token(&self, outbox: u64, token: u64) -> bool {
        let mut state = self.inner.state.lock().expect("transport budget");
        rollback_scoped(&mut state, outbox, token)
    }

    pub(crate) fn notification_written(&self, outbox: u64, token: u64) -> bool {
        self.inner.settle_notification(outbox, token)
    }

    pub(crate) fn responses_written(
        &self,
        outbox: u64,
        tokens: &[u64],
    ) -> Result<(), agent_client_protocol::Error> {
        self.inner.settle_response_frame(outbox, tokens)
    }

    pub(crate) fn settle_frame(
        &self,
        outbox: u64,
        account: &FlushAccount,
        written: bool,
        response: ReceiptKind,
    ) -> Vec<u64> {
        self.inner
            .settle_account(outbox, account, written, response)
    }

    pub(crate) fn claim_raw_responses(&self, outbox: u64, keys: &mut [String]) -> Vec<u64> {
        self.inner.claim_raw_responses(outbox, keys)
    }

    pub fn notification_ticket(&self) -> Option<WriteTicket> {
        self.inner
            .state
            .lock()
            .expect("transport budget")
            .last_notification
    }

    /// Flush index of a response id key from [`agent_client_protocol::response_admit_key`].
    pub fn response_flush(&self, id: &str) -> Option<u64> {
        self.inner
            .state
            .lock()
            .expect("transport budget")
            .response_history
            .get(id)?
            .flushed
    }

    /// Latest regular SDK or legacy response ticket for `id`, even after flush.
    pub fn admitted_response(&self, id: &str) -> Option<WriteTicket> {
        self.inner
            .state
            .lock()
            .expect("transport budget")
            .response_history
            .get(id)?
            .admitted
    }

    /// Response tickets for `id` that are still queued, in admission order.
    ///
    /// Null and duplicate ids share one key. Each admission stays visible until
    /// its own flush pop or rollback.
    pub fn response_tickets(&self, id: &str) -> Vec<WriteTicket> {
        self.inner
            .state
            .lock()
            .expect("transport budget")
            .responses
            .get(id)
            .map(|queue| queue.iter().map(|pending| pending.ticket).collect())
            .unwrap_or_default()
    }

    /// Flush index that confirmed `ticket`, once that frame has been written.
    pub fn ticket_flush(&self, ticket: WriteTicket) -> Option<u64> {
        self.inner
            .state
            .lock()
            .expect("transport budget")
            .flush_of
            .get(&ticket.id)
            .copied()
    }

    /// The handler has queued its paused notification and is still inside dispatch.
    #[cfg(any(test, feature = "test-support"))]
    pub fn mark_ready(&self) {
        self.inner.ready.notify_one();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn wait_ready(&self) {
        self.inner.ready.notified().await;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn wait_resumed(&self) {
        self.inner.resume.notified().await;
    }

    pub(crate) fn is_written(&self, ticket: WriteTicket) -> bool {
        self.ticket_flush(ticket).is_some()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn note_accepted(&self, bytes: usize) {
        self.inner.accepted.fetch_add(bytes, Ordering::SeqCst);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    pub(crate) fn note_accepted(&self, _bytes: usize) {}

    fn physical_progress(&self) -> PhysicalProgress {
        PhysicalProgress(Arc::downgrade(&self.inner))
    }

    #[cfg(any(test, feature = "test-support"))]
    fn writer_paused(&self) -> bool {
        self.is_paused()
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn writer_paused(&self) -> bool {
        false
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn register_waker(&self, waker: &Waker) {
        *self.inner.waker.lock().expect("writer waker") = Some(waker.clone());
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    pub(crate) fn register_waker(&self, _waker: &std::task::Waker) {}
}

fn admit_state(
    state: &mut State,
    kind: AdmitKind,
    bytes: usize,
    reserved: Option<WriteTicket>,
    receipt: ReceiptKind,
    outbox: u64,
) -> Result<(u64, WriteTicket), agent_client_protocol::Error> {
    if state.termination.is_some() {
        return Err(agent_client_protocol::Error::internal_error().data("transport already ended"));
    }
    if state.queued_bytes.saturating_add(bytes) > state.limit_bytes {
        return Err(agent_client_protocol::Error::internal_error().data("outbound budget exceeded"));
    }
    // Source and replay reservations already hold this payload. A second copy
    // here rejects the fork/replay response while that guard is still live.
    let token = state.next_token;
    state.next_token += 1;
    let ticket = reserved.unwrap_or_else(|| {
        let ticket = WriteTicket {
            id: state.next_ticket,
        };
        state.next_ticket += 1;
        ticket
    });
    #[cfg(any(test, feature = "test-support"))]
    {
        state.queued_items += 1;
    }
    state.queued_bytes += bytes;
    let mut pending = Pending {
        receipt,
        raw_conflict: false,
        outbox,
        token,
        bytes,
        ticket,
    };
    match &kind {
        AdmitKind::Notification => {
            state.last_notification = Some(ticket);
            state.notifications.push_back(pending);
        }
        AdmitKind::Request => state.requests.push_back(pending),
        AdmitKind::Response(id) => {
            if receipt != ReceiptKind::Exact {
                state
                    .response_history
                    .entry(id.clone())
                    .or_default()
                    .admitted = Some(ticket);
            }
            let queue = state.responses.entry(id.clone()).or_default();
            // An overlap remains ambiguous to a legacy raw writer even if
            // one side rolls back before the frame reaches the actual sink.
            for previous in queue.iter_mut().filter(|p| p.outbox == outbox) {
                previous.raw_conflict = true;
                pending.raw_conflict = true;
            }
            queue.push_back(pending);
        }
        AdmitKind::Other => state.others.push_back(pending),
    }
    state.tokens.insert(token, kind);
    Ok((token, ticket))
}

fn rollback_state(state: &mut State, token: u64) -> bool {
    let Some(kind) = state.tokens.remove(&token) else {
        return false;
    };
    let pending = match kind {
        AdmitKind::Notification => take_token(&mut state.notifications, token),
        AdmitKind::Request => take_token(&mut state.requests, token),
        AdmitKind::Response(id) => take_response(&mut state.responses, &id, token),
        AdmitKind::Other => take_token(&mut state.others, token),
    };
    let Some(pending) = pending else {
        return false;
    };
    release_queued(state, pending.bytes);
    if state.last_notification == Some(pending.ticket) {
        state.last_notification = state.notifications.back().map(|item| item.ticket);
    }
    true
}

fn rollback_scoped(state: &mut State, outbox: u64, token: u64) -> bool {
    let queue = match state.tokens.get(&token) {
        Some(AdmitKind::Notification) => Some(&state.notifications),
        Some(AdmitKind::Request) => Some(&state.requests),
        Some(AdmitKind::Response(id)) => state.responses.get(id),
        Some(AdmitKind::Other) => Some(&state.others),
        None => None,
    };
    if !queue.is_some_and(|queue| queue.iter().any(|p| p.token == token && p.outbox == outbox)) {
        return false;
    }
    rollback_state(state, token)
}

impl TransportBudgetHook for ControlInner {
    fn admit(&self, kind: AdmitKind, bytes: usize) -> Result<u64, agent_client_protocol::Error> {
        let mut state = self.state.lock().expect("transport budget");
        admit_state(&mut state, kind, bytes, None, ReceiptKind::Legacy, 0).map(|(token, _)| token)
    }

    fn admit_notification(
        &self,
        bytes: usize,
        _context: Option<&(dyn std::any::Any + Send + Sync)>,
    ) -> Result<u64, agent_client_protocol::Error> {
        let mut state = self.state.lock().expect("transport budget");
        admit_state(
            &mut state,
            AdmitKind::Notification,
            bytes,
            None,
            ReceiptKind::Exact,
            0,
        )
        .map(|(token, _)| token)
    }

    fn admit_sdk_response(
        &self,
        key: String,
        bytes: usize,
    ) -> Result<u64, agent_client_protocol::Error> {
        let mut state = self.state.lock().expect("transport budget");
        admit_state(
            &mut state,
            AdmitKind::Response(key),
            bytes,
            None,
            ReceiptKind::SdkResponse,
            0,
        )
        .map(|(token, _)| token)
    }

    fn flushed_sdk_response(&self, account: &FlushAccount) {
        let _ = self.settle_account(0, account, true, ReceiptKind::SdkResponse);
    }

    fn discarded_sdk_response(&self, account: &FlushAccount) {
        let _ = self.settle_account(0, account, false, ReceiptKind::SdkResponse);
    }

    fn admit_exact_response(
        &self,
        key: String,
        bytes: usize,
    ) -> Result<u64, agent_client_protocol::Error> {
        let mut state = self.state.lock().expect("transport budget");
        admit_state(
            &mut state,
            AdmitKind::Response(key),
            bytes,
            None,
            ReceiptKind::Exact,
            0,
        )
        .map(|(token, _)| token)
    }

    fn rollback(&self, token: u64) {
        let mut state = self.state.lock().expect("transport budget");
        let _ = rollback_scoped(&mut state, 0, token);
    }

    fn begin_dispatch(&self) {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.state
                .lock()
                .expect("transport budget")
                .active_dispatches += 1;
        }
    }

    fn end_dispatch(&self) {
        #[cfg(any(test, feature = "test-support"))]
        {
            let mut state = self.state.lock().expect("transport budget");
            state.active_dispatches = state.active_dispatches.saturating_sub(1);
        }
    }

    fn exact_notifications(&self) -> bool {
        true
    }
    fn notification_written(&self, token: u64) {
        self.settle_notification(0, token);
    }

    fn responses_written(&self, tokens: &[u64]) -> Result<(), agent_client_protocol::Error> {
        self.settle_response_frame(0, tokens)
    }

    fn flushed(&self, account: &FlushAccount) {
        let _ = self.settle_account(0, account, true, ReceiptKind::Legacy);
    }

    fn discarded(&self, account: &FlushAccount) {
        let _ = self.settle_account(0, account, false, ReceiptKind::Legacy);
    }

    fn claim_raw_responses(&self, keys: &mut [String]) -> Option<Vec<u64>> {
        Some(self.claim_raw_responses(0, keys))
    }

    fn transport_terminated(&self, reason: TransportTermination) {
        let mut state = self.state.lock().expect("transport budget");
        if state.termination.is_some() {
            return;
        }
        state.termination = Some(reason);
        let tokens: Vec<_> = state.tokens.keys().copied().collect();
        for token in tokens {
            rollback_state(&mut state, token);
        }
        drop(state);
        self.flushed.notify_waiters();
    }

    fn charge_raw(&self, bytes: usize) -> Result<u64, agent_client_protocol::Error> {
        let mut state = self.state.lock().expect("transport budget");
        charge_raw_state(&mut state, bytes)
    }

    fn release_raw(&self, token: u64) {
        let mut state = self.state.lock().expect("transport budget");
        release_raw_state(&mut state, token);
    }
}

fn take_response(
    responses: &mut HashMap<String, VecDeque<Pending>>,
    id: &str,
    token: u64,
) -> Option<Pending> {
    let index = responses
        .get(id)?
        .iter()
        .position(|pending| pending.token == token)?;
    let pending = responses.get_mut(id)?.remove(index)?;
    if responses.get(id).is_some_and(|queue| queue.is_empty()) {
        responses.remove(id);
    }
    Some(pending)
}

fn take_legacy(queue: &mut VecDeque<Pending>, outbox: u64) -> Option<Pending> {
    let index = queue
        .iter()
        .position(|pending| pending.receipt == ReceiptKind::Legacy && pending.outbox == outbox)?;
    queue.remove(index)
}

fn take_token(queue: &mut VecDeque<Pending>, token: u64) -> Option<Pending> {
    let index = queue.iter().position(|pending| pending.token == token)?;
    queue.remove(index)
}

fn release_queued(state: &mut State, bytes: usize) {
    #[cfg(any(test, feature = "test-support"))]
    {
        state.queued_items = state.queued_items.saturating_sub(1);
    }
    state.queued_bytes = state.queued_bytes.saturating_sub(bytes);
}

fn finish_pending(state: &mut State, pending: Pending, flush: u64) {
    release_pending(state, &pending);
    state.flush_of.insert(pending.ticket.id, flush);
    #[cfg(any(test, feature = "test-support"))]
    state.written.push(pending.ticket);
}

fn release_pending(state: &mut State, pending: &Pending) {
    state.tokens.remove(&pending.token);
    release_queued(state, pending.bytes);
}

fn charge_raw_state(state: &mut State, bytes: usize) -> Result<u64, agent_client_protocol::Error> {
    let Some(budget) = state.content.clone() else {
        return Ok(0);
    };
    let reservation = budget.try_reserve(1, bytes.max(1)).map_err(|_| {
        agent_client_protocol::Error::internal_error().data("content budget exceeded")
    })?;
    let token = state.next_raw;
    state.next_raw = state.next_raw.saturating_add(1).max(1);
    state.raw_holds.insert(token, reservation);
    Ok(token)
}

fn release_raw_state(state: &mut State, token: u64) {
    if token == 0 {
        return;
    }
    state.raw_holds.remove(&token);
}

/// Physical writer that can refuse bytes while a ticket is still inside the SDK.
pub struct GatedWrite<W> {
    inner: W,
    control: SdkTransportControl,
    output_idle: Option<Duration>,
    idle_timer: Option<OutputIdleTimer>,
    // A Gateway prepays before sources are admitted. When the writer drops,
    // the timer allocation drops before this reservation.
    idle_credit: Option<ContentReservation>,
    stdio_progress: Option<crate::stdio::Receipt>,
}

struct OutputIdleTimer {
    // Drop the actual allocation before returning its reservation.
    sleep: Pin<Box<tokio::time::Sleep>>,
    _credit: Option<ContentReservation>,
    _stdio_credit: Option<crate::stdio::OutputTimerPermit>,
    stdio_deadline: Option<std::time::Instant>,
    armed: bool,
}

impl<W> GatedWrite<W> {
    pub fn new(inner: W, control: SdkTransportControl) -> Self {
        Self {
            inner,
            control,
            output_idle: None,
            idle_timer: None,
            idle_credit: None,
            stdio_progress: None,
        }
    }

    pub(crate) fn with_output_idle(mut self, limit: Duration) -> Self {
        self.output_idle = Some(limit);
        self
    }

    pub(crate) fn with_stdio_progress(mut self, receipt: crate::stdio::Receipt) -> Self {
        self.stdio_progress = Some(receipt);
        self
    }

    pub(crate) fn with_prepaid_output_idle(mut self, credit: Option<ContentReservation>) -> Self {
        self.idle_credit = credit;
        self
    }

    #[cfg(test)]
    pub(crate) fn inner_mut_for_test(&mut self) -> &mut W {
        &mut self.inner
    }

    fn clear_stall(&mut self) {
        self.idle_timer = None;
        if let Some(receipt) = &self.stdio_progress {
            receipt.clear_output_idle();
        }
    }

    fn note_progress(&mut self) {
        if let Some(timer) = &mut self.idle_timer {
            timer.armed = false;
            timer.stdio_deadline = None;
        }
        if let Some(receipt) = &self.stdio_progress {
            receipt.clear_output_idle();
        }
    }

    fn idle_expired(&self) -> bool {
        let (Some(limit), Some(timer)) = (self.output_idle, self.idle_timer.as_ref()) else {
            return false;
        };
        if !timer.armed {
            return false;
        }
        match &self.stdio_progress {
            Some(receipt) => receipt.output_idle_deadline(limit) <= std::time::Instant::now(),
            None => timer.sleep.deadline() <= tokio::time::Instant::now(),
        }
    }

    fn ensure_idle_timer(&mut self) -> std::io::Result<()> {
        let Some(limit) = self.output_idle else {
            return Ok(());
        };
        if self.idle_timer.is_none() {
            let stdio_credit = match &self.stdio_progress {
                Some(receipt) => Some(
                    receipt
                        .reserve_output_timer(self.control.physical_progress())
                        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Other))?,
                ),
                None => None,
            };
            let credit = if stdio_credit.is_some() || self.idle_credit.is_some() {
                None
            } else {
                // Take the budget handle out of the transport lock before
                // reserving: other paths take these locks in the opposite order.
                let budget = self
                    .control
                    .inner
                    .state
                    .lock()
                    .expect("transport budget")
                    .content
                    .clone();
                match budget {
                    Some(budget) => Some(
                        budget
                            .try_reserve(0, std::mem::size_of::<tokio::time::Sleep>())
                            .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?,
                    ),
                    None => None,
                }
            };
            self.idle_timer = Some(OutputIdleTimer {
                sleep: Box::pin(tokio::time::sleep(limit)),
                _credit: credit,
                _stdio_credit: stdio_credit,
                stdio_deadline: None,
                armed: false,
            });
        }
        Ok(())
    }

    fn poll_stalled<T>(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<T>> {
        let Some(limit) = self.output_idle else {
            return Poll::Pending;
        };
        let timer = self.idle_timer.as_mut().expect("output idle timer");
        if !timer.armed {
            timer
                .sleep
                .as_mut()
                .reset(tokio::time::Instant::now() + limit);
            timer.armed = true;
        }
        loop {
            if let Some(receipt) = &self.stdio_progress {
                let deadline = receipt.output_idle_deadline(limit);
                if timer.stdio_deadline != Some(deadline) {
                    timer.stdio_deadline = Some(deadline);
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    timer
                        .sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + remaining);
                }
            }
            if timer.sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            // A blocking stdio worker can write bytes while poll_flush stays
            // pending. Recheck its deadline after the timer fires so that a
            // concurrent physical write cannot be mistaken for a stall.
            if let Some(receipt) = &self.stdio_progress {
                let deadline = receipt.output_idle_deadline(limit);
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if !remaining.is_zero() {
                    timer.stdio_deadline = Some(deadline);
                    timer
                        .sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + remaining);
                    if timer.sleep.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    continue;
                }
            }
            return Poll::Ready(Err(std::io::ErrorKind::TimedOut.into()));
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for GatedWrite<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // Stdio has an independently prepaid timer because its blocking
        // worker can continue after Pending. For a generic writer, do not
        // allocate a timer at all when the operation is immediately ready.
        if this.stdio_progress.is_some() {
            if let Err(error) = this.ensure_idle_timer() {
                return Poll::Ready(Err(error));
            }
        }
        if this.idle_expired() {
            return Poll::Ready(Err(std::io::ErrorKind::TimedOut.into()));
        }
        if this.control.writer_paused() {
            if let Err(error) = this.ensure_idle_timer() {
                return Poll::Ready(Err(error));
            }
            this.control.register_waker(cx.waker());
            return this.poll_stalled(cx);
        }
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    this.note_progress();
                    // A stdio wrapper may only have buffered these bytes;
                    // its blocking worker reports actual physical writes.
                    if this.stdio_progress.is_none() {
                        this.control.inner.note_physical_progress();
                    }
                }
                this.control.note_accepted(n);
                Poll::Ready(Ok(n))
            }
            Poll::Pending => {
                if let Err(error) = this.ensure_idle_timer() {
                    return Poll::Ready(Err(error));
                }
                this.poll_stalled(cx)
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.stdio_progress.is_some() {
            if let Err(error) = this.ensure_idle_timer() {
                return Poll::Ready(Err(error));
            }
        }
        if this.idle_expired() {
            return Poll::Ready(Err(std::io::ErrorKind::TimedOut.into()));
        }
        if this.control.writer_paused() {
            if let Err(error) = this.ensure_idle_timer() {
                return Poll::Ready(Err(error));
            }
            this.control.register_waker(cx.waker());
            return this.poll_stalled(cx);
        }
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(result) => {
                if result.is_ok() {
                    this.clear_stall();
                }
                Poll::Ready(result)
            }
            Poll::Pending => {
                if let Err(error) = this.ensure_idle_timer() {
                    return Poll::Ready(Err(error));
                }
                this.poll_stalled(cx)
            }
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.control.writer_paused() {
            this.control.register_waker(cx.waker());
            return Poll::Pending;
        }
        Pin::new(&mut this.inner).poll_close(cx)
    }
}
