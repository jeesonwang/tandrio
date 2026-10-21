use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use protocol::{
    ContentBudget, ContentReservation, DisplayKind, DisplaySource, ImageSpan, InvocationOutcome,
    InvocationPhase, SkillInvocationDisplay,
};
use tokio::sync::mpsc;
use tools::{SubagentSnapshot, ToolDisplayData};

use super::event_identity::EventIdentity;

use super::commands::{ExtensionOperationKind, TurnKey, TurnPreparation};
use super::TurnOutcome;

/// Confirmation from the unique outer writer. Dropping the receiver or an
/// unconfirmed transport is never a successful write receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentWriteStatus {
    Written,
    Discarded,
    Unconfirmed,
}
#[derive(Clone, Debug)]
pub struct SubagentWriteReceipt {
    sender: Arc<Mutex<Option<tokio::sync::oneshot::Sender<SubagentWriteStatus>>>>,
}
impl SubagentWriteReceipt {
    pub(crate) fn channel() -> (Self, tokio::sync::oneshot::Receiver<SubagentWriteStatus>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            Self {
                sender: Arc::new(Mutex::new(Some(tx))),
            },
            rx,
        )
    }
    pub fn confirm(&self, status: SubagentWriteStatus) {
        if let Some(tx) = self.sender.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(status);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueuedKind {
    Prompt,
    Skill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPromptView {
    pub prompt_id: String,
    pub preview: String,
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
    pub kind: QueuedKind,
    pub inject: bool,
    pub leased: bool,
}

// Tool streaming is a best-effort preview. Bound only those events so terminal
// backpressure cannot starve critical lifecycle and error notifications.
const MAX_PENDING_TOOL_OUTPUT_COST: usize = 256 * 1024;
const TOOL_OUTPUT_EVENT_OVERHEAD: usize = 64;
const OUTBOX_MAX_ITEMS: usize = 1024;
const OUTBOX_MAX_BYTES: usize = 128 * 1024 * 1024;
const OUTBOX_RESERVED_ITEMS: usize = 32;
const OUTBOX_RESERVED_BYTES: usize = 256 * 1024;

pub type EventBudget = Arc<ContentBudget>;

#[derive(Clone, Debug)]
pub enum EventDeliveryPolicy {
    Native,
    Reliable(EventBudget),
}

/// Why a turn stopped. A resource failure is [`StopCause::Error`], not [`StopCause::Cancel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopCause {
    Normal,
    TokenLimit,
    RequestLimit,
    ProviderRefusal,
    Stationarity,
    Cancel,
    Error,
}

#[derive(Debug)]
pub enum SessionSendError {
    Closed(SessionEvent),
    Budget(SessionEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOperation {
    Compacting,
    Rewinding,
}

/// Terminal compaction states. `in_progress` is not a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionTerminal {
    Completed,
    Failed,
    Cancelled,
}

/// How one summary event changes the retained public text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionSummaryOp {
    Append,
    Replace,
    Clear,
}

// Changes snapshots stay on `ChangesLedger::subscribe_display`. They are not
// session events, so a diff cannot wake the model or start a turn.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    ForkBarrier {
        done: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    },
    /// Producer-ordered neutral replay boundary; never a public wire update.
    HistoryPosition {
        before_assistant_ordinal: u64,
    },
    ConfigCommitted {
        config: Box<super::CommittedConfig>,
    },
    StreamStarted,
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolCallWriting {
        tool_index: u32,
        name: Option<String>,
    },
    Retrying {
        attempt: u32,
    },
    ToolCallPrepared {
        call_id: String,
        name: String,
        summary: String,
        display: Option<ToolDisplayData>,
    },
    ToolPhaseChanged {
        call_id: String,
        phase: InvocationPhase,
    },
    ToolStarted {
        call_id: String,
        name: String,
        summary: String,
        display: Option<ToolDisplayData>,
    },
    ToolFinished {
        call_id: String,
        name: String,
        ok: bool,
        outcome: InvocationOutcome,
        summary: String,
        preview: String,
        preview_truncated: bool,
        display: Option<ToolDisplayData>,
    },
    TodosUpdated {
        items: Vec<tools::TodoItem>,
        prompt_text: String,
        generation: u64,
    },
    SkillInvocationUpdated {
        prompt_id: String,
        phase: Option<InvocationPhase>,
        outcome: Option<InvocationOutcome>,
        display: Option<SkillInvocationDisplay>,
        error: Option<String>,
    },
    ToolOutputDelta {
        call_id: String,
        name: String,
        text: String,
    },
    Error {
        message: String,
    },
    Notice {
        text: String,
    },
    PromptQueued {
        prompt_id: String,
        preview: String,
    },
    PromptQueueState {
        running_prompt_id: Option<String>,
        running_key: Option<TurnKey>,
        queued: Vec<QueuedPromptView>,
    },
    PromptStarted {
        prompt_id: String,
        text: String,
        skill_name: Option<String>,
    },
    PromptSteered {
        prompt_id: String,
        text: String,
    },
    TurnEnded {
        prompt_id: String,
        outcome: TurnOutcome,
    },
    Usage {
        used_tokens: u64,
    },
    ModelWindows {
        context_window: u64,
        max_completion_tokens: u32,
    },
    OperationStarted {
        operation: SessionOperation,
    },
    OperationFinished {
        operation: SessionOperation,
    },
    CompactionCompleted {
        elapsed: Duration,
        before_tokens: u64,
        after_tokens: u64,
    },
    ImagesOmitted,
    ExtensionOperationUpdated {
        operation_id: String,
        epoch: u64,
        generation: u64,
        kind: ExtensionOperationKind,
        in_flight: bool,
        error: Option<String>,
    },
    McpServersUpdated {
        epoch: u64,
        operation_id: String,
        generation: u64,
        servers: Vec<mcp::McpServerInfo>,
    },
    TurnPreparing {
        prompt_id: String,
        step: TurnPreparation,
    },
    /// Aggregate child status. Child display events travel as `SubagentTranscript`
    /// and are not parent text. Usage stays off this channel.
    SubagentUpdated {
        snapshot: SubagentSnapshot,
    },
    /// One child display event. The inner event is boxed so it cannot nest directly.
    SubagentTranscript {
        written: Option<SubagentWriteReceipt>,
        source: Option<protocol::DisplaySource>,
        generation: u64,
        agent_id: String,
        event: Box<SessionEvent>,
    },
    /// Identity was persisted before this id became visible.
    DisplayStarted {
        id: String,
        kind: DisplayKind,
        source: DisplaySource,
    },
    CompactionStarted {
        id: String,
        source: DisplaySource,
        epoch: u64,
    },
    CompactionSummary {
        id: String,
        text: String,
        op: CompactionSummaryOp,
        epoch: u64,
    },
    CompactionFinished {
        id: String,
        status: CompactionTerminal,
        error: Option<String>,
        epoch: u64,
    },
    CommandTerminal {
        id: String,
        name: String,
        ok: bool,
    },
    Stopped {
        prompt_id: String,
        cause: StopCause,
    },
    /// A reverse interaction RPC started. Not emitted for a chat fallback.
    InteractionOpened {
        key: String,
    },
    InteractionClosed {
        key: String,
    },
}

impl SessionEvent {
    pub fn tool_finished(
        call_id: impl Into<String>,
        name: impl Into<String>,
        outcome: InvocationOutcome,
        summary: impl Into<String>,
        preview: impl Into<String>,
        preview_truncated: bool,
        display: Option<ToolDisplayData>,
    ) -> Self {
        let ok = outcome == InvocationOutcome::Succeeded;
        Self::ToolFinished {
            call_id: call_id.into(),
            name: name.into(),
            ok,
            outcome,
            summary: summary.into(),
            preview: preview.into(),
            preview_truncated,
            display,
        }
    }
}

struct Outbox {
    items: usize,
    bytes: usize,
}

struct Inflight {
    source: Option<(DisplaySource, u64)>,
    reservations: Vec<ContentReservation>,
    outbox_items: usize,
    outbox_bytes: usize,
}

struct DeliveryShared {
    generation: AtomicU64,
    closed: Mutex<bool>,
    policy: Mutex<EventDeliveryPolicy>,
    inflight: Mutex<VecDeque<Inflight>>,
    outbox: Mutex<Outbox>,
    stop_cause: Mutex<Option<StopCause>>,
    identity: Mutex<EventIdentity>,
    budget_failed: AtomicBool,
}

#[derive(Clone)]
pub struct SessionEventSender {
    source: Option<(DisplaySource, u64)>,
    tx: mpsc::UnboundedSender<SessionEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    max_pending_tool_output_cost: usize,
    shared: Arc<DeliveryShared>,
}

/// Observers can publish while the actor is alive without keeping its stream open.
#[derive(Clone)]
pub(crate) struct WeakSessionEventSender {
    tx: mpsc::WeakUnboundedSender<SessionEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    max_pending_tool_output_cost: usize,
    shared: Arc<DeliveryShared>,
}

/// Identity of one dequeued Reliable event. A token can only release its own
/// source reservation, even when later child events finish before a root turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventWriteToken(u64);
static NEXT_EVENT_WRITE_TOKEN: AtomicU64 = AtomicU64::new(1);

pub struct SessionEventReceiver {
    last_write_token: Option<EventWriteToken>,
    last_source: Option<(DisplaySource, u64)>,
    rx: mpsc::UnboundedReceiver<SessionEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    shared: Arc<DeliveryShared>,
    /// Content reservations for events already dequeued. They stay charged until
    /// [`Self::finish_write`] after the bytes have been written.
    pending_content: VecDeque<(EventWriteToken, Vec<ContentReservation>)>,
}

pub fn session_event_channel() -> (SessionEventSender, SessionEventReceiver) {
    session_event_channel_with_limit(MAX_PENDING_TOOL_OUTPUT_COST)
}

fn session_event_channel_with_limit(
    max_pending_tool_output_cost: usize,
) -> (SessionEventSender, SessionEventReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let pending_tool_output_cost = Arc::new(AtomicUsize::new(0));
    let shared = Arc::new(DeliveryShared {
        generation: AtomicU64::new(0),
        closed: Mutex::new(false),
        policy: Mutex::new(EventDeliveryPolicy::Native),
        inflight: Mutex::new(VecDeque::new()),
        outbox: Mutex::new(Outbox { items: 0, bytes: 0 }),
        stop_cause: Mutex::new(None),
        identity: Mutex::new(EventIdentity::new(String::new(), String::new())),
        budget_failed: AtomicBool::new(false),
    });
    (
        SessionEventSender {
            source: None,
            tx,
            pending_tool_output_cost: pending_tool_output_cost.clone(),
            max_pending_tool_output_cost,
            shared: Arc::clone(&shared),
        },
        SessionEventReceiver {
            last_write_token: None,
            last_source: None,
            rx,
            pending_tool_output_cost,
            shared,
            pending_content: VecDeque::new(),
        },
    )
}

impl SessionEventSender {
    pub fn set_turn_generation(&self, turn: &str, generation: u64) {
        self.set_turn(turn);
        self.shared.generation.store(generation, Ordering::SeqCst);
    }
    pub fn scoped_turn(&self, turn: &str, generation: u64) -> Self {
        let mut sender = self.clone();
        let mut source = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .source();
        source.owner.turn_id = Some(turn.into());
        sender.source = Some((source, generation));
        sender
    }

    pub fn with_policy(self, policy: EventDeliveryPolicy) -> Self {
        *self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = policy;
        self
    }

    pub fn is_reliable(&self) -> bool {
        matches!(
            *self
                .shared
                .policy
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            EventDeliveryPolicy::Reliable(_)
        )
    }

    pub fn bind_identity(
        &self,
        session_id: &str,
        executor_id: &str,
        session_path: &std::path::Path,
        history_epoch: u64,
    ) {
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *identity = EventIdentity::new(session_id, executor_id);
        identity.bind_session(session_path, history_epoch);
    }

    /// Update the epoch used by later sources. Already written projection rows stay.
    pub fn set_history_epoch(&self, history_epoch: u64) {
        self.shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_history_epoch(history_epoch);
    }

    pub fn history_epoch(&self) -> u64 {
        self.shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .history_epoch()
    }

    pub fn set_turn(&self, turn_id: &str) {
        self.shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_turn(turn_id);
    }

    pub fn alloc_tool_display_id(&self, provider_call_id: &str) -> Result<String, String> {
        if !self.is_reliable() {
            return Ok(provider_call_id.to_string());
        }
        self.shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .alloc_tool_display_id(provider_call_id)
    }

    pub fn display_id(&self, kind: DisplayKind) -> Result<(String, DisplaySource), String> {
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = identity.display_id(kind)?;
        let source = identity.source();
        Ok((id, source))
    }

    pub(crate) fn bind_native_assistant(
        &self,
        item: &protocol::AssistantItem,
    ) -> Result<(), String> {
        if self.is_reliable() {
            let next = self
                .shared
                .identity
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .bind_native_assistant(item)?;
            self.send(SessionEvent::HistoryPosition {
                before_assistant_ordinal: next,
            })
            .map_err(|_| "history boundary delivery failed".to_string())
        } else {
            Ok(())
        }
    }

    pub fn note_budget_failure(&self) {
        self.shared.budget_failed.store(true, Ordering::Release);
        self.set_stop_cause(StopCause::Error);
    }

    pub fn budget_failed(&self) -> bool {
        self.shared.budget_failed.load(Ordering::Acquire)
    }

    pub fn clear_budget_failure(&self) {
        self.shared.budget_failed.store(false, Ordering::Release);
    }

    pub(crate) fn reserve_content(
        &self,
        items: usize,
        bytes: usize,
    ) -> Result<Option<ContentReservation>, ()> {
        let Some(budget) = self.budget() else {
            return Ok(None);
        };
        budget.try_reserve(items, bytes).map(Some).map_err(|_| ())
    }

    pub fn set_stop_cause(&self, cause: StopCause) {
        *self
            .shared
            .stop_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cause);
    }

    pub fn take_stop_cause(&self) -> Option<StopCause> {
        self.shared
            .stop_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    pub(crate) fn downgrade(&self) -> WeakSessionEventSender {
        WeakSessionEventSender {
            tx: self.tx.downgrade(),
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: Arc::clone(&self.shared),
        }
    }

    #[allow(clippy::result_large_err)]
    pub fn send(&self, event: SessionEvent) -> Result<(), SessionSendError> {
        if self.is_reliable() {
            return self.send_reliable(event, Vec::new());
        }
        let cost = tool_output_cost(&event);
        if cost > 0 && !self.reserve_tool_output(cost) {
            return Ok(());
        }
        match self.tx.send(event) {
            Ok(()) => Ok(()),
            Err(error) => {
                if cost > 0 {
                    self.pending_tool_output_cost
                        .fetch_sub(cost, Ordering::AcqRel);
                }
                Err(SessionSendError::Closed(error.0))
            }
        }
    }

    pub(crate) fn send_with_reservations(
        &self,
        event: SessionEvent,
        reservations: Vec<ContentReservation>,
    ) -> Result<(), SessionSendError> {
        if self.is_reliable() {
            return self.send_reliable(event, reservations);
        }
        self.send(event)
    }

    fn send_reliable(
        &self,
        event: SessionEvent,
        carried: Vec<ContentReservation>,
    ) -> Result<(), SessionSendError> {
        // Sending and charging one event are one operation relative to recv/drop.
        let closed = self
            .shared
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *closed {
            return Err(SessionSendError::Closed(event));
        }
        let control = event_is_control(&event);
        let bytes = event_payload_bytes(&event);
        let reservations = if !carried.is_empty() {
            carried
        } else if control {
            Vec::new()
        } else if let Some(budget) = self.budget().as_ref() {
            match budget.try_reserve(1, bytes) {
                Ok(reservation) => vec![reservation],
                Err(_) => return Err(SessionSendError::Budget(event)),
            }
        } else {
            Vec::new()
        };
        if !self.acquire_outbox(control, 1, bytes) {
            return Err(SessionSendError::Budget(event));
        }
        let source = self.source.clone().or_else(|| {
            Some((
                self.shared
                    .identity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .source(),
                self.shared.generation.load(Ordering::SeqCst),
            ))
        });
        match self.tx.send(event) {
            Ok(()) => {
                self.shared
                    .inflight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back(Inflight {
                        source,
                        reservations,
                        outbox_items: 1,
                        outbox_bytes: bytes,
                    });
                Ok(())
            }
            Err(error) => {
                self.release_outbox(1, bytes);
                Err(SessionSendError::Closed(error.0))
            }
        }
    }

    fn budget(&self) -> Option<EventBudget> {
        match &*self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            EventDeliveryPolicy::Reliable(budget) => Some(Arc::clone(budget)),
            EventDeliveryPolicy::Native => None,
        }
    }

    fn acquire_outbox(&self, control: bool, items: usize, bytes: usize) -> bool {
        let mut outbox = self
            .shared
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (item_limit, byte_limit) = if control {
            (OUTBOX_MAX_ITEMS, OUTBOX_MAX_BYTES)
        } else {
            (
                OUTBOX_MAX_ITEMS.saturating_sub(OUTBOX_RESERVED_ITEMS),
                OUTBOX_MAX_BYTES.saturating_sub(OUTBOX_RESERVED_BYTES),
            )
        };
        let next_items = outbox.items.saturating_add(items);
        let next_bytes = outbox.bytes.saturating_add(bytes);
        if next_items > item_limit
            || next_bytes > byte_limit
            || next_items > OUTBOX_MAX_ITEMS
            || next_bytes > OUTBOX_MAX_BYTES
        {
            return false;
        }
        outbox.items = next_items;
        outbox.bytes = next_bytes;
        true
    }

    fn release_outbox(&self, items: usize, bytes: usize) {
        let mut outbox = self
            .shared
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        outbox.items = outbox.items.saturating_sub(items);
        outbox.bytes = outbox.bytes.saturating_sub(bytes);
    }

    fn reserve_tool_output(&self, cost: usize) -> bool {
        self.pending_tool_output_cost
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                pending
                    .checked_add(cost)
                    .filter(|next| *next <= self.max_pending_tool_output_cost)
            })
            .is_ok()
    }
}

impl WeakSessionEventSender {
    pub(crate) fn frozen_test_sender(&self) -> Option<SessionEventSender> {
        Some(SessionEventSender {
            source: Some((
                self.shared
                    .identity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .source(),
                self.shared.generation.load(Ordering::SeqCst),
            )),
            tx: self.tx.upgrade()?,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: self.shared.clone(),
        })
    }

    pub(crate) fn pending_content_bytes(&self) -> usize {
        self.shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .flat_map(|entry| entry.reservations.iter())
            .map(ContentReservation::bytes)
            .sum()
    }
    pub(crate) fn note_budget_failure(&self) {
        self.shared.budget_failed.store(true, Ordering::Release);
        *self
            .shared
            .stop_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(StopCause::Error);
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn send(&self, event: SessionEvent) -> Result<(), SessionSendError> {
        let Some(tx) = self.tx.upgrade() else {
            return Err(SessionSendError::Closed(event));
        };
        SessionEventSender {
            source: None,
            tx,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: Arc::clone(&self.shared),
        }
        .send(event)
    }
}

impl SessionEventReceiver {
    pub fn last_source(&self) -> Option<(DisplaySource, u64)> {
        self.last_source.clone()
    }

    pub async fn recv(&mut self) -> Option<SessionEvent> {
        let event = self.rx.recv().await?;
        self.detach_content(&event);
        Some(event)
    }

    pub fn try_recv(&mut self) -> Result<SessionEvent, mpsc::error::TryRecvError> {
        let event = self.rx.try_recv()?;
        self.detach_content(&event);
        Ok(event)
    }

    /// Release the oldest dequeued event after its bytes are written. Sequential
    /// Native/child consumers retain this API. Consumers that acknowledge out of
    /// dequeue order must use `finish_write_token` instead.
    pub fn finish_write(&mut self) {
        self.pending_content.pop_front();
    }

    pub fn last_write_token(&self) -> Option<EventWriteToken> {
        self.last_write_token
    }

    /// Confirm only this event, independent of dequeue order. Repeated or
    /// foreign tokens do not release another event's reservation.
    pub fn finish_write_token(&mut self, token: EventWriteToken) {
        if let Some(index) = self
            .pending_content
            .iter()
            .position(|entry| entry.0 == token)
        {
            self.pending_content.remove(index);
        }
    }

    fn detach_content(&mut self, event: &SessionEvent) {
        self.last_write_token = None;
        let _delivery = self
            .shared
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.release_tool_output(event);
        let Some(inflight) = self
            .shared
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
        else {
            return;
        };
        let mut outbox = self
            .shared
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.last_source = inflight.source;
        outbox.items = outbox.items.saturating_sub(inflight.outbox_items);
        outbox.bytes = outbox.bytes.saturating_sub(inflight.outbox_bytes);
        let token = EventWriteToken(NEXT_EVENT_WRITE_TOKEN.fetch_add(1, Ordering::Relaxed));
        self.last_write_token = Some(token);
        self.pending_content
            .push_back((token, inflight.reservations));
    }

    fn release_tool_output(&self, event: &SessionEvent) {
        let cost = tool_output_cost(event);
        if cost > 0 {
            self.pending_tool_output_cost
                .fetch_sub(cost, Ordering::AcqRel);
        }
    }
}

impl Drop for SessionEventReceiver {
    fn drop(&mut self) {
        let mut closed = self
            .shared
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *closed = true;
        self.rx.close();
        while let Ok(event) = self.rx.try_recv() {
            if !matches!(
                *self
                    .shared
                    .policy
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()),
                EventDeliveryPolicy::Reliable(_)
            ) {
                self.release_tool_output(&event);
            }
        }
        self.shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        let mut outbox = self
            .shared
            .outbox
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        outbox.items = 0;
        outbox.bytes = 0;
        self.pending_content.clear();
    }
}

fn event_is_control(event: &SessionEvent) -> bool {
    match event {
        // A transcript is content when the inner event is content. Terminal
        // wrappers keep the reserved quota.
        SessionEvent::SubagentTranscript { event, .. } => event_is_control(event),
        SessionEvent::ForkBarrier { .. }
        | SessionEvent::HistoryPosition { .. }
        | SessionEvent::Stopped { .. }
        | SessionEvent::TurnEnded { .. }
        | SessionEvent::Error { .. }
        | SessionEvent::StreamStarted
        | SessionEvent::Retrying { .. }
        | SessionEvent::OperationStarted { .. }
        | SessionEvent::OperationFinished { .. }
        | SessionEvent::PromptQueued { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ConfigCommitted { .. }
        | SessionEvent::ModelWindows { .. }
        | SessionEvent::DisplayStarted { .. }
        | SessionEvent::CompactionStarted { .. }
        | SessionEvent::CompactionFinished { .. }
        | SessionEvent::CommandTerminal { .. }
        | SessionEvent::Notice { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::SkillInvocationUpdated { .. }
        | SessionEvent::ExtensionOperationUpdated { .. }
        | SessionEvent::McpServersUpdated { .. }
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::ToolPhaseChanged { .. }
        | SessionEvent::InteractionOpened { .. }
        | SessionEvent::InteractionClosed { .. } => true,
        // Prompt text, queue bodies, and subagent status carry payload. They
        // are not exempted by labeling them control events.
        SessionEvent::TextDelta { .. }
        | SessionEvent::ReasoningDelta { .. }
        | SessionEvent::ToolCallWriting { .. }
        | SessionEvent::ToolCallPrepared { .. }
        | SessionEvent::ToolStarted { .. }
        | SessionEvent::ToolFinished { .. }
        | SessionEvent::TodosUpdated { .. }
        | SessionEvent::ToolOutputDelta { .. }
        | SessionEvent::PromptQueueState { .. }
        | SessionEvent::PromptStarted { .. }
        | SessionEvent::PromptSteered { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::CompactionSummary { .. }
        | SessionEvent::SubagentUpdated { .. } => false,
    }
}

fn event_payload_bytes(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::TextDelta { text }
        | SessionEvent::ReasoningDelta { text }
        | SessionEvent::Notice { text }
        | SessionEvent::Error { message: text }
        | SessionEvent::PromptSteered { text, .. }
        | SessionEvent::CompactionSummary { text, .. } => text.len(),
        SessionEvent::PromptStarted {
            text, skill_name, ..
        } => text.len() + skill_name.as_ref().map(String::len).unwrap_or(0),
        SessionEvent::ToolOutputDelta { text, .. } => text.len(),
        SessionEvent::ToolCallPrepared { summary, .. }
        | SessionEvent::ToolStarted { summary, .. } => summary.len(),
        SessionEvent::ToolFinished {
            summary, preview, ..
        } => summary.len() + preview.len(),
        SessionEvent::ToolCallWriting { name, .. } => name.as_ref().map(String::len).unwrap_or(0),
        SessionEvent::PromptQueued { preview, .. } => preview.len(),
        SessionEvent::PromptQueueState { queued, .. } => queued
            .iter()
            .map(|row| row.text.len().saturating_add(row.preview.len()))
            .sum(),
        SessionEvent::TodosUpdated {
            items, prompt_text, ..
        } => {
            prompt_text.len()
                + items
                    .iter()
                    .map(|item| item.id.len().saturating_add(item.content.len()))
                    .sum::<usize>()
        }
        SessionEvent::SkillInvocationUpdated { error, display, .. } => {
            error.as_ref().map(String::len).unwrap_or(0)
                + display.as_ref().map(skill_display_bytes).unwrap_or(0)
        }
        SessionEvent::ExtensionOperationUpdated { error, .. } => {
            error.as_ref().map(String::len).unwrap_or(0)
        }
        SessionEvent::McpServersUpdated { servers, .. } => servers
            .iter()
            .map(|server| {
                server.name.len() + server.last_error.as_ref().map(String::len).unwrap_or(0)
            })
            .sum(),
        SessionEvent::CommandTerminal { name, .. } => name.len(),
        SessionEvent::DisplayStarted { id, .. } | SessionEvent::CompactionStarted { id, .. } => {
            id.len()
        }
        SessionEvent::CompactionFinished { id, error, .. } => {
            id.len() + error.as_ref().map(String::len).unwrap_or(0)
        }
        SessionEvent::SubagentUpdated { snapshot } => subagent_snapshot_bytes(snapshot),
        SessionEvent::SubagentTranscript { event, .. } => event_payload_bytes(event),
        SessionEvent::StreamStarted
        | SessionEvent::Retrying { .. }
        | SessionEvent::ToolPhaseChanged { .. }
        | SessionEvent::TurnEnded { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ConfigCommitted { .. }
        | SessionEvent::ModelWindows { .. }
        | SessionEvent::OperationStarted { .. }
        | SessionEvent::OperationFinished { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::ForkBarrier { .. }
        | SessionEvent::HistoryPosition { .. }
        | SessionEvent::Stopped { .. }
        | SessionEvent::InteractionOpened { .. }
        | SessionEvent::InteractionClosed { .. } => 0,
    }
}

fn skill_display_bytes(display: &SkillInvocationDisplay) -> usize {
    display.name.len()
        + display.original_input.len()
        + display.args_preview.len()
        + display.body_preview.len()
}

fn subagent_snapshot_bytes(snapshot: &SubagentSnapshot) -> usize {
    snapshot.message.as_ref().map(String::len).unwrap_or(0)
        + snapshot.task_line.as_ref().map(String::len).unwrap_or(0)
        + snapshot
            .activity_name
            .as_ref()
            .map(String::len)
            .unwrap_or(0)
        + snapshot
            .activity_summary
            .as_ref()
            .map(String::len)
            .unwrap_or(0)
        + snapshot
            .reload_failure
            .as_ref()
            .map(String::len)
            .unwrap_or(0)
}

fn tool_output_cost(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::ToolOutputDelta { text, .. } => {
            text.len().saturating_add(TOOL_OUTPUT_EVENT_OVERHEAD)
        }
        _ => 0,
    }
}

#[derive(Debug)]
pub enum SubscribeError {
    AlreadySubscribed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn weak_observer_does_not_keep_the_event_stream_open() {
        let (tx, mut rx) = session_event_channel();
        let observer = tx.downgrade();
        observer
            .send(SessionEvent::Notice {
                text: "live".into(),
            })
            .unwrap();
        drop(tx);
        assert!(matches!(rx.recv().await, Some(SessionEvent::Notice { text }) if text == "live"));
        assert!(tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .unwrap()
            .is_none());
        assert!(observer
            .send(SessionEvent::Notice {
                text: "stopped".into()
            })
            .is_err());
    }

    #[tokio::test]
    async fn pending_tool_output_is_bounded_and_capacity_recovers() {
        let (tx, mut rx) = session_event_channel_with_limit(70);
        tx.send(SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "1234".into(),
        })
        .unwrap();
        tx.send(SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "drop".into(),
        })
        .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(SessionEvent::ToolOutputDelta { text, .. }) if text == "1234"
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        tx.send(SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "again".into(),
        })
        .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(SessionEvent::ToolOutputDelta { text, .. }) if text == "again"
        ));
    }
}
