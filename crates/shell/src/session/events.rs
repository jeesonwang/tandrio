use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use protocol::{
    ContentBudget, ContentReservation, DisplayKind, DisplaySource, ImageSpan, InvocationOutcome,
    InvocationPhase, SkillInvocationDisplay,
};
use tokio::sync::mpsc;
use tools::{AgentSnapshot, LogAvailability, TerminationReason, ToolDisplayData};

use super::event_identity::EventIdentity;
use super::processing::PresentationSource;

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
/// A prepaid physical-output barrier. Both endpoints share the owner until
/// the receiver is gone and the last forwarding receipt has been dropped.
struct OutputBarrierState {
    sender: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    receipts: AtomicUsize,
    receipts_dropped: tokio::sync::Notify,
    _hold: Option<ContentReservation>,
    // Fields drop in declaration order. Signal only after _hold has refunded
    // its credit, even if the last receipt is still running its destructor.
    #[cfg(any(test, feature = "test-support"))]
    refunded: std::sync::OnceLock<tokio_util::sync::DropGuard>,
}

pub struct OutputBarrierReceipt {
    state: Arc<OutputBarrierState>,
}

pub(crate) struct OutputBarrierWaiter {
    state: Arc<OutputBarrierState>,
    receiver: tokio::sync::oneshot::Receiver<()>,
}

impl Clone for OutputBarrierReceipt {
    fn clone(&self) -> Self {
        self.state.receipts.fetch_add(1, Ordering::AcqRel);
        Self {
            state: self.state.clone(),
        }
    }
}

impl Drop for OutputBarrierReceipt {
    fn drop(&mut self) {
        if self.state.receipts.fetch_sub(1, Ordering::AcqRel) == 1 {
            // The waiter shares this state, including the sender. Close an
            // unconfirmed channel when its last possible writer disappears.
            self.abandon();
            self.state.receipts_dropped.notify_one();
        }
    }
}

impl std::fmt::Debug for OutputBarrierReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputBarrierReceipt")
            .finish_non_exhaustive()
    }
}

impl OutputBarrierReceipt {
    pub(crate) fn channel(
        budget: Option<&Arc<ContentBudget>>,
    ) -> Result<(Self, OutputBarrierWaiter), protocol::BudgetExceeded> {
        // Pay for the two channel endpoints, forwarding state and the v1
        // release acknowledgement before allocating them.
        let hold = budget
            .map(|budget| budget.try_reserve(0, 1024))
            .transpose()?;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let state = Arc::new(OutputBarrierState {
            sender: Mutex::new(Some(sender)),
            receipts: AtomicUsize::new(1),
            receipts_dropped: tokio::sync::Notify::new(),
            _hold: hold,
            #[cfg(any(test, feature = "test-support"))]
            refunded: std::sync::OnceLock::new(),
        });
        Ok((
            Self {
                state: state.clone(),
            },
            OutputBarrierWaiter { state, receiver },
        ))
    }

    pub fn confirm(&self) {
        if let Some(sender) = self
            .state
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = sender.send(());
        }
    }

    pub fn abandon(&self) {
        self.state
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

impl OutputBarrierWaiter {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn wait_for_refund_for_test(self) -> Result<(), ()> {
        // Register while the waiter still owns the state. The receipt count
        // reaches zero before the receipt drops its own Arc.
        let refunded = tokio_util::sync::CancellationToken::new();
        self.state
            .refunded
            .set(refunded.clone().drop_guard())
            .map_err(|_| ())?;
        self.wait().await?;
        refunded.cancelled().await;
        Ok(())
    }

    pub(crate) async fn wait(self) -> Result<(), ()> {
        let Self { state, receiver } = self;
        receiver.await.map_err(|_| ())?;
        loop {
            let notified = state.receipts_dropped.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if state.receipts.load(Ordering::Acquire) == 0 {
                break;
            }
            notified.await;
        }
        // Release the waiter's share. A receipt may still be dropping its Arc.
        drop(state);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct SubagentWriteReceipt {
    sender: Arc<Mutex<Option<tokio::sync::oneshot::Sender<SubagentWriteStatus>>>>,
}
impl SubagentWriteReceipt {
    pub fn channel() -> (Self, tokio::sync::oneshot::Receiver<SubagentWriteStatus>) {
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
    ReliablePrepared(EventBudget, Arc<super::EventProcessingAdmission>),
    ReliableCompletion(EventBudget, Arc<super::ChildCompletionAdmission>),
}

impl EventDeliveryPolicy {
    fn same_policy(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Native, Self::Native) => true,
            (Self::Reliable(a), Self::Reliable(b)) => Arc::ptr_eq(a, b),
            (Self::ReliablePrepared(a, x), Self::ReliablePrepared(b, y)) => {
                Arc::ptr_eq(a, b) && Arc::ptr_eq(x, y)
            }
            (Self::ReliableCompletion(a, x), Self::ReliableCompletion(b, y)) => {
                Arc::ptr_eq(a, b) && Arc::ptr_eq(x, y)
            }
            _ => false,
        }
    }
    pub fn budget(&self) -> Option<&EventBudget> {
        match self {
            Self::Native => None,
            Self::Reliable(budget)
            | Self::ReliablePrepared(budget, _)
            | Self::ReliableCompletion(budget, _) => Some(budget),
        }
    }
}

/// Why a turn stopped. A resource failure is [`StopCause::Error`], not [`StopCause::Cancel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopCause {
    Normal,
    /// A successful turn had no conclusive provider stop reason.
    Unknown,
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

/// Synchronous helpers return only the classification. The caller's empty
/// error slot receives the original event, without allocating or copying it.
/// Keep that slot alive for as long as the former owned error, and take it when
/// returning to the public API or retrying. No shared state or callback is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionSendFailure {
    Closed,
    Budget,
}

impl SessionSendFailure {
    pub(crate) fn is_budget(self) -> bool {
        matches!(self, Self::Budget)
    }
}

impl SessionSendError {
    pub(crate) fn store(self, slot: &mut Option<Self>) -> SessionSendFailure {
        assert!(slot.is_none(), "send error slot must be empty");
        let failure = match &self {
            Self::Closed(_) => SessionSendFailure::Closed,
            Self::Budget(_) => SessionSendFailure::Budget,
        };
        *slot = Some(self);
        failure
    }
}

struct OutputBudgetCheck<'a> {
    pinned: Option<&'a ContentReservation>,
    own_sent_bytes: usize,
    cannot_fit: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentEventCorrelation {
    pub root_session_id: String,
    pub parent_session_id: Option<String>,
    pub session_id: String,
    pub agent_path: String,
    pub turn_id: Option<String>,
    pub tool_call_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOperation {
    ReviewingCommand,
    ReviewingTool,
    Compacting,
    Rewinding,
}

/// Bind native assistant rows to the display produced by this sample.
#[derive(Clone, Copy)]
pub(crate) enum AssistantDelivery {
    Unopened,
    Stream { byte_offset: usize },
    TerminalRows,
}

/// One display allocation and its exact immutable envelope source. Keeping the
/// sender with the DTO prevents a later history rewrite from restamping it.
pub struct DisplayAllocation {
    pub id: String,
    pub source: DisplaySource,
    pub reservation: Option<ContentReservation>,
    pub sender: SessionEventSender,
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

/// Cache statistics accumulated from committed primary samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheUsageSnapshot {
    pub last_input_tokens: Option<u64>,
    pub last_cached_input_tokens: Option<u64>,
    pub total_input_tokens: u64,
    pub total_cached_input_tokens: u64,
    pub cache_counts_incomplete: bool,
    pub reported_zero: bool,
}

impl From<&chat::TokenLedger> for CacheUsageSnapshot {
    fn from(ledger: &chat::TokenLedger) -> Self {
        Self {
            last_input_tokens: ledger.last_input_tokens,
            last_cached_input_tokens: ledger.last_cached_input_tokens,
            total_input_tokens: ledger.total_input_tokens,
            total_cached_input_tokens: ledger.total_cached_input_tokens,
            cache_counts_incomplete: ledger.cache_counts_incomplete,
            reported_zero: ledger.reported_zero,
        }
    }
}

impl CacheUsageSnapshot {
    /// Cache counters are cumulative, but a reported zero belongs only to the
    /// exact projection that produced it.
    pub(super) fn for_projection(ledger: &chat::TokenLedger, valid: bool) -> Self {
        Self {
            reported_zero: valid && ledger.reported_zero,
            ..Self::from(ledger)
        }
    }

    /// Pair this ledger reading with the occupancy of the same context.
    pub fn event(self, used_tokens: u64) -> SessionEvent {
        self.event_for_display(Some(used_tokens))
    }

    /// Pair this ledger reading with an optional display occupancy.
    /// `None` encodes `used_tokens = 0, used_known = false` so UIs clear stale values.
    pub fn event_for_display(self, used_tokens: Option<u64>) -> SessionEvent {
        let (used_tokens, used_known) = match used_tokens {
            Some(used_tokens) => (used_tokens, true),
            None => (0, false),
        };
        SessionEvent::Usage {
            used_tokens,
            used_known,
            last_input_tokens: self.last_input_tokens,
            last_cached_input_tokens: self.last_cached_input_tokens,
            total_input_tokens: self.total_input_tokens,
            total_cached_input_tokens: self.total_cached_input_tokens,
            cache_counts_incomplete: self.cache_counts_incomplete,
            reported_zero: self.reported_zero,
        }
    }
}

impl SessionEvent {
    /// Return context occupancy and cache counters from a root usage event.
    pub fn usage(&self) -> Option<(u64, CacheUsageSnapshot)> {
        match *self {
            Self::Usage {
                used_tokens,
                used_known,
                last_input_tokens,
                last_cached_input_tokens,
                total_input_tokens,
                total_cached_input_tokens,
                cache_counts_incomplete,
                reported_zero,
            } if used_known => Some((
                used_tokens,
                CacheUsageSnapshot {
                    last_input_tokens,
                    last_cached_input_tokens,
                    total_input_tokens,
                    total_cached_input_tokens,
                    cache_counts_incomplete,
                    reported_zero,
                },
            )),
            _ => None,
        }
    }

    /// Return cache counters from a usage event regardless of occupancy knowledge.
    pub fn cache_usage(&self) -> Option<CacheUsageSnapshot> {
        match *self {
            Self::Usage {
                last_input_tokens,
                last_cached_input_tokens,
                total_input_tokens,
                total_cached_input_tokens,
                cache_counts_incomplete,
                reported_zero,
                ..
            } => Some(CacheUsageSnapshot {
                last_input_tokens,
                last_cached_input_tokens,
                total_input_tokens,
                total_cached_input_tokens,
                cache_counts_incomplete,
                reported_zero,
            }),
            _ => None,
        }
    }
}

// Changes snapshots stay on `ChangesLedger::subscribe_display`. They are not
// session events, so a diff cannot wake the model or start a turn.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    ForkBarrier {
        done: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    },
    /// Wait for the already accepted output prefix to reach its actual writer.
    OutputBarrier {
        receipt: OutputBarrierReceipt,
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
    ReasoningStarted,
    ReasoningDelta {
        text: String,
    },
    ReasoningFinished {
        duration_ms: Option<u64>,
    },
    ToolCallWriting {
        tool_index: u32,
        name: Option<String>,
    },
    Retrying {
        request_id: String,
        attempt: u32,
        max_retries: u32,
        delay: Duration,
        reason: sampler::RetryReasonKind,
    },
    RetryAttemptStarted {
        request_id: String,
        attempt: u32,
    },
    ToolCallPrepared {
        call_id: String,
        name: String,
        summary: String,
        display: Option<ToolDisplayData>,
    },
    /// Link a streamed display row to the final call recorded in history.
    ToolCallReconciled {
        call_id: String,
        provider_call_id: String,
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
    /// The client-owned terminal reference must be written before its release.
    ToolTerminalAvailable {
        call_id: String,
        terminal_id: String,
        written: tools::TerminalPresentationAck,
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
    ToolOutputBytes {
        call_id: String,
        name: String,
        text: String,
        bytes: Vec<u8>,
    },
    Error {
        message: String,
    },
    CommandsChanged {
        commands: Vec<crate::slash_commands::AvailableCommand>,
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
    /// An accepted operation completed without starting a foreground turn.
    /// Supervisors settle that prompt; an accepted idle client message can
    /// additionally request an error-idle update without a running turn.
    PromptCompletedBeforeStart {
        prompt_id: String,
        outcome: TurnOutcome,
        report_idle: bool,
    },
    TurnEnded {
        report: Option<Arc<protocol::BackgroundTaskReport>>,
        prompt_id: String,
        outcome: TurnOutcome,
    },
    Usage {
        used_tokens: u64,
        used_known: bool,
        last_input_tokens: Option<u64>,
        last_cached_input_tokens: Option<u64>,
        total_input_tokens: u64,
        total_cached_input_tokens: u64,
        cache_counts_incomplete: bool,
        reported_zero: bool,
    },
    ModelWindows {
        context_window: u64,
        context_window_known: bool,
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
    /// A reply or note committed to this recipient's inbox. Never assistant text.
    AgentMessageReceived {
        message_id: String,
        sender_path: String,
        body: String,
        background_tasks: Option<protocol::BackgroundTaskReport>,
        truncated: bool,
        is_result: bool,
    },
    /// Aggregate child status. Child display events travel as `SubagentTranscript`
    /// and are not parent text. Usage stays off this channel.
    SubagentUpdated {
        snapshot: AgentSnapshot,
    },
    /// A terminal aggregate patch, paid by the accepted child completion.
    SubagentStatusChanged {
        patch: tools::SubagentStatusPatch,
    },
    /// One child display event. The inner event is boxed so it cannot nest directly.
    SubagentTranscript {
        written: Option<SubagentWriteReceipt>,
        source: Option<protocol::DisplaySource>,
        generation: u64,
        agent_id: String,
        correlation: AgentEventCorrelation,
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
    TaskStarted {
        origin: tools::TaskOrigin,
        detached: bool,
        session_id: String,
        task_id: String,
        tool_call_id: Option<String>,
        command: String,
        description: Option<String>,
        cwd: Option<String>,
        started_at_ms: u64,
        correlation: Option<AgentEventCorrelation>,
    },
    TaskCompleted {
        session_id: String,
        task_id: String,
        tool_call_id: Option<String>,
        label: String,
        duration_ms: u64,
        termination: TerminationReason,
        output_drain_incomplete: bool,
        cleanup_unconfirmed: bool,
        log_availability: LogAvailability,
        summary: String,
        correlation: Option<AgentEventCorrelation>,
    },
    BackgroundWakeStarted {
        turn_id: String,
        task_ids: Vec<String>,
    },
    EffectivePermissionModeChanged {
        executor_session_id: String,
        workspace: Option<protocol::WorkspaceIdentity>,
        configured_mode: super::PermissionMode,
        effective_mode: super::PermissionMode,
        trust: crate::host::WorkspaceTrust,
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
    source: Option<Arc<PresentationSource>>,
    reservations: Vec<ContentReservation>,
    processing: Option<super::processing::ProcessingClaim>,
    // Every reliable event owns exactly one outbox item. Reuse that former
    // constant field for the count of preceding ordinary Native packets.
    preceding_native: usize,
    outbox_bytes: usize,
    uses_local_outbox: bool,
}

#[derive(Default)]
struct InflightQueue {
    entries: VecDeque<Inflight>,
    trailing_native: usize,
}
impl InflightQueue {
    fn take_plain(&mut self) -> Option<Inflight> {
        if let Some(front) = self.entries.front_mut() {
            if front.preceding_native > 0 {
                front.preceding_native -= 1;
                return None;
            }
            self.entries.pop_front()
        } else {
            self.trailing_native = self
                .trailing_native
                .checked_sub(1)
                .expect("ordinary native delivery metadata");
            None
        }
    }
}

/// Future queue snapshots own ordinary outbox and content reservations. This
/// belongs to the actor, not the terminal ledger; no sender keeps the actor alive.
pub(crate) struct QueueFunding {
    pub(crate) workspace: Arc<protocol::ContentWorkspace>,
    outbox: QueueOutbox,
}
struct QueueOutbox {
    shared: std::sync::Weak<DeliveryShared>,
    items: usize,
    bytes: usize,
}

/// Outbox slots held before a route switch. Processing and source claims are
/// still obtained from the actual event when it is prepared.
pub(crate) struct RouteOutboxReservation {
    policy: EventDeliveryPolicy,
    outbox: Option<QueueOutbox>,
}

pub(crate) struct PreparedRouteRefresh {
    window: PreparedSessionEvent,
    usage: PreparedSessionEvent,
    policy: EventDeliveryPolicy,
    windows: sampler::ModelWindows,
}

impl PreparedRouteRefresh {
    pub(crate) fn windows(&self) -> sampler::ModelWindows {
        self.windows
    }

    /// The receiver closes under this same lock. Publish both ordinary queue
    /// nodes without letting another producer send between them.
    pub(crate) fn publish(mut self) -> Result<(), ()> {
        let shared = self.window.sender.shared.clone();
        let closed = shared
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *closed || self.window.sender.tx.is_closed() {
            return Err(());
        }
        let policy = shared
            .policy
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !policy.same_policy(&self.policy) {
            return Err(());
        }
        self.window.enqueue_route_notification()?;
        self.usage.enqueue_route_notification()
    }
}
impl Drop for QueueOutbox {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            let mut outbox = shared.outbox.lock().unwrap_or_else(|e| e.into_inner());
            // Receiver Drop retires transport capacity before these future
            // actor obligations drop; content guards still follow real owners.
            outbox.items = outbox.items.saturating_sub(self.items);
            outbox.bytes = outbox.bytes.saturating_sub(self.bytes);
        }
    }
}
pub(crate) struct PreparedQueueFunding {
    workspace: Arc<protocol::ContentWorkspace>,
    extra: Option<ContentReservation>,
    presupplied_items: usize,
    presupplied_bytes: usize,
    outbox: Option<QueueOutbox>,
}
impl PreparedQueueFunding {
    pub(crate) fn commit(mut self, slot: &mut Option<QueueFunding>) {
        if let Some(extra) = self.extra.take() {
            self.workspace.supply(extra);
        }
        self.presupplied_items = 0;
        self.presupplied_bytes = 0;
        let mut outbox = self.outbox.take().expect("prepared queue outbox");
        if let Some(funding) = slot {
            funding.outbox.items += std::mem::take(&mut outbox.items);
            funding.outbox.bytes += std::mem::take(&mut outbox.bytes);
        } else {
            *slot = Some(QueueFunding {
                workspace: Arc::clone(&self.workspace),
                outbox,
            });
        }
    }
}
impl Drop for PreparedQueueFunding {
    fn drop(&mut self) {
        if self.presupplied_items != 0 || self.presupplied_bytes != 0 {
            self.workspace
                .reclaim_unused(self.presupplied_items, self.presupplied_bytes);
        }
    }
}

pub(crate) enum PreparedQueuedNotice {
    Direct {
        event: Box<SessionEvent>,
    },
    Prepaid {
        prepared: Box<PreparedSessionEvent>,
        from_current_items: usize,
        from_current_bytes: usize,
    },
}

impl PreparedQueuedNotice {
    pub(crate) fn send(self, events: &SessionEventSender) -> bool {
        match self {
            Self::Direct { event } => {
                let _ = events.send(*event);
                true
            }
            Self::Prepaid { prepared, .. } => {
                let mut failure = None;
                prepared.send(&mut failure).is_ok()
            }
        }
    }

    pub(crate) fn rollback(self, current: Option<&mut QueueFunding>) {
        let Self::Prepaid {
            mut prepared,
            from_current_items,
            from_current_bytes,
        } = self
        else {
            return;
        };
        if let Some(inflight) = prepared.inflight.take() {
            let mut outbox = prepared
                .sender
                .shared
                .outbox
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !inflight.uses_local_outbox {
                let rel_items = 1usize.saturating_sub(from_current_items);
                let rel_bytes = inflight.outbox_bytes.saturating_sub(from_current_bytes);
                outbox.items = outbox.items.saturating_sub(rel_items);
                outbox.bytes = outbox.bytes.saturating_sub(rel_bytes);
                if let Some(cur) = current {
                    cur.outbox.items += from_current_items;
                    cur.outbox.bytes += from_current_bytes;
                }
            }
            drop(outbox);
            drop(inflight);
        }
    }
}

pub(crate) struct PreparedSessionEvent {
    sender: SessionEventSender,
    event: Option<SessionEvent>,
    inflight: Option<Inflight>,
    usage_origin: Option<RouteUsageOrigin>,
}

impl PreparedSessionEvent {
    /// The caller holds the delivery lock and validated the route policy.
    fn enqueue_route_notification(&mut self) -> Result<(), ()> {
        let event = self.event.take().expect("prepared route notification");
        let inflight = self.inflight.take();
        debug_assert!(self.usage_origin.is_some());
        debug_assert!(inflight
            .as_ref()
            .and_then(|lease| lease.processing.as_ref())
            .is_none_or(|claim| claim.completion.is_none() && claim.presentation.is_none()));
        match self
            .sender
            .tx
            .send(QueuedEvent::new(event, self.usage_origin, inflight))
        {
            Ok(()) => Ok(()),
            Err(error) => {
                self.inflight = error.0.into_parts().2.flatten();
                Err(())
            }
        }
    }

    pub(crate) fn can_bind_start(&self, prompt_id: &str, generation: u64) -> bool {
        let Some(inflight) = self.inflight.as_ref() else {
            return true;
        };
        let Some(source) = inflight.source.as_ref() else {
            return false;
        };
        if source.source.owner.turn_id.as_deref() != Some(prompt_id)
            || source.generation != generation
        {
            return false;
        }
        match inflight
            .processing
            .as_ref()
            .and_then(|claim| claim.presentation.as_ref())
        {
            None => true,
            Some(presentation) => {
                Arc::strong_count(presentation) == 1
                    && presentation
                        .sources
                        .first()
                        .is_some_and(|first| Arc::ptr_eq(first, source))
            }
        }
    }

    /// Rebind a fully reserved, still unpublished start to the source that was
    /// activated after the waiting-question rewrite committed. The provisional
    /// source has the same owner and string sizes, so its existing processing
    /// and fanout reservations cover this exact source as well.
    pub(crate) fn bind_committed_start(&mut self, prompt_id: &str, generation: u64) -> bool {
        let Some(inflight) = self.inflight.as_mut() else {
            return true;
        };
        let policy = self
            .sender
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let identity = self
            .sender
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let source = match policy {
            EventDeliveryPolicy::ReliablePrepared(_, _)
            | EventDeliveryPolicy::ReliableCompletion(_, _) => {
                let Some(source) = identity.presentation_source.clone() else {
                    return false;
                };
                source
            }
            EventDeliveryPolicy::Reliable(_) => Arc::new(PresentationSource {
                source: identity.source_for_turn(prompt_id),
                generation,
                _hold: None,
            }),
            EventDeliveryPolicy::Native => return false,
        };
        if source.generation != generation
            || source.source.owner.turn_id.as_deref() != Some(prompt_id)
        {
            return false;
        }
        let Some(previous) = inflight.source.as_ref() else {
            return false;
        };
        if previous.source.owner != source.source.owner || previous.generation != generation {
            return false;
        }
        if let Some(presentation) = inflight
            .processing
            .as_mut()
            .and_then(|claim| claim.presentation.as_mut())
        {
            let Some(presentation) = Arc::get_mut(presentation) else {
                return false;
            };
            let Some(first) = presentation.sources.first_mut() else {
                return false;
            };
            if !Arc::ptr_eq(first, previous) {
                return false;
            }
            *first = source.clone();
        }
        inflight.source = Some(source);
        true
    }

    pub(crate) fn steered_prompt_id(&self) -> Option<&str> {
        match self.event.as_ref() {
            Some(SessionEvent::PromptSteered { prompt_id, .. }) => Some(prompt_id),
            _ => None,
        }
    }
    pub(crate) fn fill_committed_config(
        &mut self,
        fill: impl FnOnce(std::collections::BTreeSet<String>) -> super::CommittedConfig,
    ) {
        let SessionEvent::ConfigCommitted { config } =
            self.event.take().expect("prepared notification")
        else {
            unreachable!("configuration notification")
        };
        let mut config = *config;
        let disabled = std::mem::take(&mut config.unavailable_providers);
        // Free the admitted superset before rebuilding the actual committed
        // view. Its existing source guard and processing workspace remain held.
        drop(config);
        self.event = Some(SessionEvent::ConfigCommitted {
            config: Box::new(fill(disabled)),
        });
    }
    pub(crate) fn config(&self) -> &super::CommittedConfig {
        match self.event.as_ref().expect("prepared notification") {
            SessionEvent::ConfigCommitted { config } => config,
            _ => unreachable!("configuration notification"),
        }
    }
    pub(crate) fn send(
        mut self,
        failure: &mut Option<SessionSendError>,
    ) -> Result<(), SessionSendFailure> {
        let event = self.event.take().expect("prepared event");
        if self.inflight.is_none() {
            return self
                .sender
                .send_with_usage_origin(event, self.usage_origin)
                .map_err(|error| error.store(failure));
        }
        let closed = self
            .sender
            .shared
            .closed
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(SessionSendError::Closed(event).store(failure));
        }
        if self.usage_origin.is_some() {
            let inflight = self.inflight.take().expect("prepared source");
            debug_assert!(inflight
                .processing
                .as_ref()
                .is_none_or(|claim| claim.completion.is_none()));
            let presentation = inflight
                .processing
                .as_ref()
                .and_then(|claim| claim.presentation.clone());
            match self
                .sender
                .tx
                .send(QueuedEvent::new(event, self.usage_origin, Some(inflight)))
            {
                Ok(()) => {
                    drop(closed);
                    if let Some(presentation) = presentation {
                        presentation.commit();
                    }
                    return Ok(());
                }
                Err(error) => {
                    let (event, _, inline) = error.0.into_parts();
                    self.inflight = inline.flatten();
                    return Err(SessionSendError::Closed(event).store(failure));
                }
            }
        }
        match self.sender.tx.send(QueuedEvent::new(event, None, None)) {
            Ok(()) => {
                let mut inflight = self.inflight.take().expect("prepared source");
                let presentation = inflight
                    .processing
                    .as_ref()
                    .and_then(|claim| claim.presentation.clone());
                if let Some(lease) = inflight
                    .processing
                    .as_mut()
                    .and_then(|claim| claim.completion.as_mut())
                {
                    lease.committed = true;
                    if let Some(entry) = lease.entry.as_mut() {
                        entry.start_source = None;
                        if inflight.uses_local_outbox {
                            let mut outbox = entry
                                .local_outbox
                                .take()
                                .expect("reserved local completion");
                            // Inflight now owns the exact queue charge. The
                            // reservation returns any unused bytes on Drop.
                            outbox.items = 0;
                            outbox.bytes -= inflight.outbox_bytes;
                        }
                    }
                }
                let mut queue = self
                    .sender
                    .shared
                    .inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                inflight.preceding_native = std::mem::take(&mut queue.trailing_native);
                queue.entries.push_back(inflight);
                drop(queue);
                drop(closed);
                if let Some(presentation) = presentation {
                    presentation.commit();
                }
                Ok(())
            }
            Err(error) => Err(SessionSendError::Closed(error.0.into_parts().0).store(failure)),
        }
    }
}
impl Drop for PreparedSessionEvent {
    fn drop(&mut self) {
        if let Some(inflight) = self.inflight.take() {
            if !inflight.uses_local_outbox {
                self.sender.release_outbox(1, inflight.outbox_bytes);
            }
            // Claim Drop takes only retained metadata, never DeliveryShared.closed.
            drop(inflight);
        }
    }
}

// A flat funding index owned by the existing delivery channel. Each node is
// paid before its Box and prompt id are allocated. The channel itself supplies
// session/executor identity, so another actor cannot borrow these entries.
struct CompletionEntry {
    id: u64,
    prompt_id: String,
    epoch: u64,
    generation: Option<u64>,
    source: Arc<PresentationSource>,
    /// A separately paid, unpublished slot. Only actual start binds its epoch
    /// and generation; it is never shared before that one mutation.
    start_source: Option<Arc<PresentationSource>>,
    workspace: Arc<protocol::ContentWorkspace>,
    presentation: Option<Arc<super::EventPresentation>>,
    local_outbox: Option<QueueOutbox>,
    _metadata: ContentReservation,
    next: Option<Box<CompletionEntry>>,
}
fn remove_completion(
    head: &mut Option<Box<CompletionEntry>>,
    id: u64,
) -> Option<Box<CompletionEntry>> {
    let mut link = head;
    loop {
        if link.as_ref()?.id == id {
            let mut entry = link.take()?;
            *link = entry.next.take();
            return Some(entry);
        }
        link = &mut link.as_mut()?.next;
    }
}
pub(crate) struct PreparedCompletion {
    shared: std::sync::Weak<DeliveryShared>,
    id: Option<u64>,
}
impl PreparedCompletion {
    pub(crate) fn commit(mut self) {
        self.id = None;
    }
}
impl Drop for PreparedCompletion {
    fn drop(&mut self) {
        if let (Some(shared), Some(id)) = (self.shared.upgrade(), self.id.take()) {
            let _closed = shared.closed.lock().unwrap_or_else(|e| e.into_inner());
            remove_completion(
                &mut shared.completions.lock().unwrap_or_else(|e| e.into_inner()),
                id,
            );
        }
    }
}
pub(crate) struct CompletionLease {
    shared: std::sync::Weak<DeliveryShared>,
    entry: Option<Box<CompletionEntry>>,
    committed: bool,
}
impl Drop for CompletionLease {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let (Some(shared), Some(mut entry)) = (self.shared.upgrade(), self.entry.take()) {
            // prepare/send hold closed already; neither rollback nor guard Drop
            // recursively acquires it. A closed receiver clears this index.
            let mut entries = shared.completions.lock().unwrap_or_else(|e| e.into_inner());
            if shared.receiver_dropped.load(Ordering::Acquire) {
                return;
            }
            entry.next = entries.take();
            *entries = Some(entry);
        }
    }
}

type TurnReport = Option<Arc<protocol::BackgroundTaskReport>>;
type ReportWaiters =
    std::collections::HashMap<String, Vec<tokio::sync::oneshot::Sender<TurnReport>>>;

struct DeliveryShared {
    reports: Mutex<ReportWaiters>,
    generation: AtomicU64,
    completions: Mutex<Option<Box<CompletionEntry>>>,
    receiver_dropped: AtomicBool,
    closed: Mutex<bool>,
    policy: Mutex<EventDeliveryPolicy>,
    inflight: Mutex<InflightQueue>,
    outbox: Mutex<Outbox>,
    stop_cause: Mutex<Option<StopCause>>,
    turn_stop_log: super::turn_stop::TurnStopLog,
    identity: Mutex<EventIdentity>,
    budget_failed: AtomicBool,
    effective_permission: Mutex<Option<EffectivePermissionSnapshot>>,
}

#[derive(Clone, PartialEq, Eq)]
struct EffectivePermissionSnapshot {
    executor_session_id: String,
    workspace: Option<protocol::WorkspaceIdentity>,
    configured_mode: super::PermissionMode,
    effective_mode: super::PermissionMode,
    trust: crate::host::WorkspaceTrust,
}

/// Origin metadata for one route refresh event, carried with the event itself.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteUsageOrigin {
    Window,
    Usage { context_window: u64 },
}

// Inline storage retains the existing queue-node size and avoids a heap
// allocation for every ordinary event.
#[allow(clippy::large_enum_variant)]
enum QueuedEvent {
    Plain(SessionEvent),
    RouteWindow {
        context_window: u64,
        context_window_known: bool,
        max_completion_tokens: u32,
        inflight: Option<Inflight>,
    },
    RouteUsage {
        used_tokens: u64,
        used_known: bool,
        cache: CacheUsageSnapshot,
        context_window: u64,
        inflight: Option<Inflight>,
    },
}
impl QueuedEvent {
    fn new(
        event: SessionEvent,
        origin: Option<RouteUsageOrigin>,
        inflight: Option<Inflight>,
    ) -> Self {
        match (event, origin) {
            (
                SessionEvent::ModelWindows {
                    context_window,
                    context_window_known,
                    max_completion_tokens,
                },
                Some(RouteUsageOrigin::Window),
            ) => Self::RouteWindow {
                context_window,
                context_window_known,
                max_completion_tokens,
                inflight,
            },
            (
                SessionEvent::Usage {
                    used_tokens,
                    used_known,
                    last_input_tokens,
                    last_cached_input_tokens,
                    total_input_tokens,
                    total_cached_input_tokens,
                    cache_counts_incomplete,
                    reported_zero,
                },
                Some(RouteUsageOrigin::Usage { context_window }),
            ) => Self::RouteUsage {
                used_tokens,
                used_known,
                cache: CacheUsageSnapshot {
                    last_input_tokens,
                    last_cached_input_tokens,
                    total_input_tokens,
                    total_cached_input_tokens,
                    cache_counts_incomplete,
                    reported_zero,
                },
                context_window,
                inflight,
            },
            (event, None) => {
                assert!(inflight.is_none());
                Self::Plain(event)
            }
            _ => unreachable!("route usage origin must match its event"),
        }
    }
    // None means an ordinary event whose lease remains in the existing FIFO;
    // Some(None) means a Native route event with no lease.
    fn into_parts(
        self,
    ) -> (
        SessionEvent,
        Option<RouteUsageOrigin>,
        Option<Option<Inflight>>,
    ) {
        match self {
            Self::Plain(event) => (event, None, None),
            Self::RouteWindow {
                context_window,
                context_window_known,
                max_completion_tokens,
                inflight,
            } => (
                SessionEvent::ModelWindows {
                    context_window,
                    context_window_known,
                    max_completion_tokens,
                },
                Some(RouteUsageOrigin::Window),
                Some(inflight),
            ),
            Self::RouteUsage {
                used_tokens,
                used_known,
                cache,
                context_window,
                inflight,
            } => (
                cache.event_for_display(used_known.then_some(used_tokens)),
                Some(RouteUsageOrigin::Usage { context_window }),
                Some(inflight),
            ),
        }
    }
}

#[derive(Clone)]
pub struct SessionEventSender {
    source: Option<Arc<PresentationSource>>,
    invalid_scope: bool,
    tx: mpsc::UnboundedSender<QueuedEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    max_pending_tool_output_cost: usize,
    shared: Arc<DeliveryShared>,
}

/// Observers can publish while the actor is alive without keeping its stream open.
#[derive(Clone)]
pub(crate) struct WeakSessionEventSender {
    tx: mpsc::WeakUnboundedSender<QueuedEvent>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    max_pending_tool_output_cost: usize,
    shared: Arc<DeliveryShared>,
}

/// Identity of one dequeued Reliable event. A token can only release its own
/// source reservation, even when later child events finish before a root turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventWriteToken(u64);
static NEXT_EVENT_WRITE_TOKEN: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub(crate) struct EventSourceAccess(std::sync::Weak<DeliveryShared>);
impl EventSourceAccess {
    pub(crate) fn same_channel(&self, other: &Self) -> bool {
        std::sync::Weak::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn snapshot(
        &self,
        budget: &Arc<ContentBudget>,
    ) -> Result<Arc<PresentationSource>, ()> {
        self.snapshot_owned(budget, false)
    }
    pub(crate) fn root_snapshot(
        &self,
        budget: &Arc<ContentBudget>,
    ) -> Result<Arc<PresentationSource>, ()> {
        self.snapshot_owned(budget, true)
    }
    fn snapshot_owned(
        &self,
        budget: &Arc<ContentBudget>,
        resident: bool,
    ) -> Result<Arc<PresentationSource>, ()> {
        let shared = self.0.upgrade().ok_or(())?;
        let closed = shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(());
        }
        let mut identity = shared.identity.lock().unwrap_or_else(|e| e.into_inner());
        let generation = shared.generation.load(Ordering::SeqCst);
        if let Some(source) = &identity.presentation_source {
            if source.source.history_epoch == identity.history_epoch()
                && source.generation == generation
                && source.belongs_to(budget)
            {
                return Ok(source.clone());
            }
        }
        let hold = budget
            .try_reserve(
                0,
                identity.source_bytes().saturating_add(
                    std::mem::size_of::<PresentationSource>() + 2 * std::mem::size_of::<usize>(),
                ),
            )
            .map_err(|_| ())?;
        let snapshot = Arc::new(PresentationSource {
            source: identity.source(),
            generation,
            _hold: Some(hold),
        });
        if resident {
            identity.activate_source(snapshot.clone());
        }
        Ok(snapshot)
    }
}

type PendingContent = (
    EventWriteToken,
    Vec<ContentReservation>,
    Option<super::processing::ProcessingClaim>,
    Option<Arc<PresentationSource>>,
);

pub struct SessionEventReceiver {
    last_write_token: Option<EventWriteToken>,
    last_source: Option<Arc<PresentationSource>>,
    rx: mpsc::UnboundedReceiver<QueuedEvent>,
    last_usage_origin: Option<RouteUsageOrigin>,
    pending_tool_output_cost: Arc<AtomicUsize>,
    shared: Arc<DeliveryShared>,
    discard_unforwarded_child_terminals: bool,
    /// Content reservations for events already dequeued. They stay charged until
    /// [`Self::finish_write`] after the bytes have been written.
    pending_content: VecDeque<PendingContent>,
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
        reports: Default::default(),
        generation: AtomicU64::new(0),
        completions: Mutex::new(None),
        receiver_dropped: AtomicBool::new(false),
        closed: Mutex::new(false),
        policy: Mutex::new(EventDeliveryPolicy::Native),
        inflight: Mutex::new(InflightQueue::default()),
        outbox: Mutex::new(Outbox { items: 0, bytes: 0 }),
        stop_cause: Mutex::new(None),
        turn_stop_log: Default::default(),
        identity: Mutex::new(EventIdentity::new(String::new(), String::new())),
        budget_failed: AtomicBool::new(false),
        effective_permission: Mutex::new(None),
    });
    (
        SessionEventSender {
            source: None,
            invalid_scope: false,
            tx,
            pending_tool_output_cost: pending_tool_output_cost.clone(),
            max_pending_tool_output_cost,
            shared: Arc::clone(&shared),
        },
        SessionEventReceiver {
            last_write_token: None,
            last_source: None,
            last_usage_origin: None,
            rx,
            pending_tool_output_cost,
            shared,
            discard_unforwarded_child_terminals: false,
            pending_content: VecDeque::new(),
        },
    )
}

impl SessionEventSender {
    pub(crate) fn publish_effective_permission_if_changed(
        &self,
        executor_session_id: &str,
        workspace: Option<&protocol::WorkspaceIdentity>,
        configured_mode: super::PermissionMode,
        trust: crate::host::WorkspaceTrust,
    ) -> super::PermissionMode {
        let effective_mode = configured_mode.effective_for_trust(trust);
        let next = EffectivePermissionSnapshot {
            executor_session_id: executor_session_id.to_owned(),
            workspace: workspace.cloned(),
            configured_mode,
            effective_mode,
            trust,
        };
        let changed = {
            let mut slot = self
                .shared
                .effective_permission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.as_ref() == Some(&next) {
                false
            } else {
                *slot = Some(next);
                true
            }
        };
        if changed {
            let _ = self.send(SessionEvent::EffectivePermissionModeChanged {
                executor_session_id: executor_session_id.to_owned(),
                workspace: workspace.cloned(),
                configured_mode,
                effective_mode,
                trust,
            });
        }
        effective_mode
    }

    pub(crate) fn processing_admission(&self) -> Option<Arc<super::EventProcessingAdmission>> {
        match &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()) {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => Some(admission.clone()),
            EventDeliveryPolicy::ReliableCompletion(_, admission) => {
                Some(admission.processing_admission())
            }
            _ => None,
        }
    }

    pub(crate) fn send_local_turn_ended(
        &self,
        prompt_id: &str,
        text_written: bool,
        cancelled: bool,
    ) -> Result<(), ()> {
        let outcome = if cancelled {
            TurnOutcome::Cancelled
        } else if text_written {
            TurnOutcome::Empty
        } else {
            TurnOutcome::Error {
                message: super::processing::COMPLETION_RESOURCE_ERROR.to_owned(),
            }
        };
        let result = self.send_turn_ended(prompt_id, &outcome);
        if result.is_err() {
            self.abandon_unsent_local_completion(prompt_id);
        }
        result
    }

    /// Retire only the active, unpublished terminal reservation. An accepted
    /// start or text frame remains owned by its own inflight token.
    fn abandon_unsent_local_completion(&self, prompt_id: &str) {
        let _closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        let generation = self.shared.generation.load(Ordering::SeqCst);
        if self.invalid_scope
            || self.source.as_ref().is_some_and(|source| {
                source.generation != generation
                    || source.source.owner.turn_id.as_deref() != Some(prompt_id)
            })
        {
            return;
        }
        let identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if identity.active_turn() != prompt_id {
            return;
        }
        let mut entries = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cursor = entries.as_deref();
        while let Some(entry) = cursor {
            if entry.prompt_id == prompt_id
                && entry.generation == Some(generation)
                && entry.local_outbox.is_some()
            {
                let id = entry.id;
                remove_completion(&mut entries, id);
                break;
            }
            cursor = entry.next.as_deref();
        }
    }

    pub(super) fn settle_report(&self, id: &str, report: TurnReport) {
        let list = self
            .shared
            .reports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        for tx in list.into_iter().flatten() {
            let _ = tx.send(report.clone());
        }
    }
    pub(super) fn close_reports(&self) {
        self.shared
            .reports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
    pub(crate) fn send_turn_ended(&self, prompt_id: &str, outcome: &TurnOutcome) -> Result<(), ()> {
        self.send_turn_ended_with_report(prompt_id, outcome, None)
    }
    /// Only the answer preview is clipped. Prepared consumers receive the
    /// same frozen report as the local receipt, charged to the terminal slot.
    pub(super) fn send_turn_ended_with_report(
        &self,
        prompt_id: &str,
        outcome: &TurnOutcome,
        report: TurnReport,
    ) -> Result<(), ()> {
        self.settle_report(prompt_id, report.clone());
        let prepared = matches!(
            &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
            EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
        );
        if !prepared {
            return self
                .send(SessionEvent::TurnEnded {
                    report,
                    prompt_id: prompt_id.to_owned(),
                    outcome: outcome.clone(),
                })
                .map_err(|_| ());
        }
        let clipped = match outcome {
            TurnOutcome::Completed { final_text }
            | TurnOutcome::WaitingUser {
                message: final_text,
                ..
            } => {
                let mut end = final_text
                    .len()
                    .min(super::processing::COMPLETION_NOTICE_BYTES);
                while !final_text.is_char_boundary(end) {
                    end -= 1;
                }
                if end < final_text.len() {
                    end += final_text[end..].chars().next().expect("suffix").len_utf8();
                }
                Some(&final_text[..end])
            }
            _ => None,
        };
        let requested = prompt_id.len().saturating_add(match outcome {
            TurnOutcome::Completed { .. } => clipped.expect("completed prefix").len(),
            TurnOutcome::Error { message } | TurnOutcome::RejectedInteraction { message, .. } => {
                message.len()
            }
            TurnOutcome::WaitingUser {
                question_id,
                message,
            } => question_id
                .len()
                .saturating_add(clipped.unwrap_or(message).len()),
            _ => 0,
        });
        if self.invalid_scope {
            return Err(());
        }
        let generation = if let Some(snapshot) = &self.source {
            if snapshot.source.owner.turn_id.as_deref() != Some(prompt_id) {
                return Err(());
            }
            snapshot.generation
        } else {
            self.shared.generation.load(Ordering::SeqCst)
        };
        let entries = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cursor = entries.as_deref();
        let workspace = loop {
            let entry = cursor.ok_or(())?;
            if entry.prompt_id == prompt_id && entry.generation == Some(generation) {
                break entry.workspace.clone();
            }
            cursor = entry.next.as_deref();
        };
        drop(entries);
        let can_copy = workspace.ensure_available(requested).is_ok();
        let outcome = match outcome {
            TurnOutcome::Completed { .. } if can_copy => TurnOutcome::Completed {
                final_text: clipped.expect("completed prefix").to_owned(),
            },
            TurnOutcome::WaitingUser { question_id, .. } if can_copy => TurnOutcome::WaitingUser {
                question_id: question_id.clone(),
                message: clipped.expect("waiting prefix").to_owned(),
            },
            TurnOutcome::Error { .. } if !can_copy => TurnOutcome::Error {
                message: super::processing::COMPLETION_RESOURCE_ERROR.to_owned(),
            },
            TurnOutcome::RejectedInteraction { code, .. } if !can_copy => {
                TurnOutcome::RejectedInteraction {
                    code: *code,
                    message: super::processing::COMPLETION_RESOURCE_ERROR.to_owned(),
                }
            }
            _ if can_copy => outcome.clone(),
            _ => return Err(()),
        };
        match self.send(SessionEvent::TurnEnded {
            report,
            prompt_id: prompt_id.to_owned(),
            outcome,
        }) {
            Ok(()) => Ok(()),
            Err(SessionSendError::Budget(SessionEvent::TurnEnded {
                report: Some(_),
                outcome,
                ..
            })) if self.shared.generation.load(Ordering::SeqCst) == generation => {
                // Only the bounded terminal was prepaid. A report may need
                // extra space, but must never strand a previously accepted
                // turn. The failed lease rolls back; local/mail owners still
                // hold the complete report and the business outcome.
                const DIAGNOSTIC: &str =
                    "Background task report could not be displayed: content budget exceeded.";
                tracing::warn!("{DIAGNOSTIC}");
                let _ = self.send(SessionEvent::Notice {
                    text: DIAGNOSTIC.into(),
                });
                self.send(SessionEvent::TurnEnded {
                    report: None,
                    prompt_id: prompt_id.to_owned(),
                    outcome,
                })
                .map_err(|_| ())
            }
            Err(_) => Err(()),
        }
    }

    pub(crate) fn prepare_completion(&self, prompt_id: &str) -> Result<PreparedCompletion, ()> {
        self.prepare_completion_entry(prompt_id, false)
    }

    pub(crate) fn prepare_local_completion(
        &self,
        prompt_id: &str,
    ) -> Result<PreparedCompletion, ()> {
        self.prepare_completion_entry(prompt_id, true)
    }

    fn prepare_completion_entry(
        &self,
        prompt_id: &str,
        local: bool,
    ) -> Result<PreparedCompletion, ()> {
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let budget = match &policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => budget,
            _ => {
                return Ok(PreparedCompletion {
                    shared: Arc::downgrade(&self.shared),
                    id: None,
                });
            }
        };
        let (source, start_source) = {
            let identity = self
                .shared
                .identity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let bytes = identity.source_bytes_for_turn(prompt_id).saturating_add(
                std::mem::size_of::<PresentationSource>() + 2 * std::mem::size_of::<usize>(),
            );
            let before_hold = budget.try_reserve(0, bytes).map_err(|_| ())?;
            let start_hold = budget.try_reserve(0, bytes).map_err(|_| ())?;
            (
                Arc::new(PresentationSource {
                    source: identity.source_for_turn(prompt_id),
                    generation: self.shared.generation.load(Ordering::SeqCst),
                    _hold: Some(before_hold),
                }),
                Arc::new(PresentationSource {
                    source: identity.source_for_turn(prompt_id),
                    generation: 0,
                    _hold: Some(start_hold),
                }),
            )
        };
        let epoch = source.source.history_epoch;
        let metadata = budget
            .try_reserve(0, std::mem::size_of::<CompletionEntry>() + prompt_id.len())
            .map_err(|_| ())?;
        // Metadata/provider IO runs outside all delivery and completion locks.
        let (workspace, presentation) = match &policy {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => (
                admission.prepare_completion(prompt_id).map_err(|_| ())?,
                None,
            ),
            EventDeliveryPolicy::ReliableCompletion(_, admission) => {
                admission.prepare_completion(prompt_id, &source)?
            }
            _ => unreachable!("completion policy"),
        };
        let closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed
            || self
                .shared
                .identity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .history_epoch()
                != epoch
        {
            return Err(());
        }
        let mut entries = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cursor = entries.as_deref();
        while let Some(entry) = cursor {
            if entry.prompt_id == prompt_id && entry.epoch == epoch {
                return Err(());
            }
            cursor = entry.next.as_deref();
        }
        let local_outbox = if local {
            // An accepted local turn can finish with Empty or this bounded
            // error. Keep its terminal slot even if unrelated events fill the
            // queue while command execution or the output reader is paused.
            let bytes = std::mem::size_of::<SessionEvent>()
                .saturating_add(prompt_id.len())
                .saturating_add(super::processing::COMPLETION_RESOURCE_ERROR.len());
            if !self.acquire_outbox(true, 1, bytes) {
                return Err(());
            }
            Some(QueueOutbox {
                shared: Arc::downgrade(&self.shared),
                items: 1,
                bytes,
            })
        } else {
            None
        };
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        *entries = Some(Box::new(CompletionEntry {
            id,
            prompt_id: prompt_id.to_owned(),
            epoch,
            generation: None,
            source,
            start_source: Some(start_source),
            workspace,
            presentation,
            local_outbox,
            _metadata: metadata,
            next: entries.take(),
        }));
        Ok(PreparedCompletion {
            shared: Arc::downgrade(&self.shared),
            id: Some(id),
        })
    }
    pub(crate) fn finish_before_start(&self, prompt_id: &str) {
        self.settle_report(prompt_id, None);
        let _closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cursor = entries.as_deref();
        let mut id = None;
        while let Some(entry) = cursor {
            if entry.prompt_id == prompt_id && entry.generation.is_none() {
                id = Some(entry.id);
                break;
            }
            cursor = entry.next.as_deref();
        }
        if let Some(id) = id {
            remove_completion(&mut entries, id);
        }
    }
    /// Check the existing prepaid completion before a durable answer rewrite.
    /// The unpublished start slot itself remains owned by the completion entry.
    pub(crate) fn can_set_turn_generation(&self, turn: &str) -> bool {
        let prepared = matches!(
            *self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
            EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
        );
        let closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return false;
        }
        if !prepared {
            return true;
        }
        let identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entries = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cursor = entries.as_deref();
        while let Some(entry) = cursor {
            if entry.prompt_id == turn && entry.generation.is_none() {
                return entry.source.source.owner.session_id == identity.session_id()
                    && entry.source.source.owner.executor_id.as_deref()
                        == Some(identity.executor_id())
                    && entry.start_source.as_ref().is_some_and(|source| {
                        Arc::strong_count(source) == 1 && Arc::weak_count(source) == 0
                    })
                    && entry.presentation.as_ref().is_none_or(|presentation| {
                        Arc::strong_count(presentation) == 1
                            && Arc::weak_count(presentation) == 0
                            && presentation
                                .sources
                                .first()
                                .is_some_and(|source| Arc::ptr_eq(source, &entry.source))
                    });
            }
            cursor = entry.next.as_deref();
        }
        false
    }

    /// Roll back an activated source only when its start never entered the
    /// reliable stream. A published start must settle through its real token.
    pub(crate) fn abandon_unpublished_start(&self, turn: &str, generation: u64) {
        let _closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut entries = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cursor = entries.as_deref();
        let mut found = None;
        while let Some(entry) = cursor {
            if entry.prompt_id == turn && entry.generation == Some(generation) {
                found = Some(entry.id);
                break;
            }
            cursor = entry.next.as_deref();
        }
        if let Some(id) = found {
            remove_completion(&mut entries, id);
        }
        if self.shared.generation.load(Ordering::SeqCst) == generation
            && identity.active_turn() == turn
        {
            identity.set_turn("");
        }
    }

    #[cfg(feature = "test-local-accepted")]
    pub(crate) fn local_accepted_identity(&self) -> (String, u64) {
        let identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (
            identity.active_turn().to_owned(),
            self.shared.generation.load(Ordering::SeqCst),
        )
    }

    pub fn set_turn_generation(&self, turn: &str, generation: u64) -> bool {
        let prepared = matches!(
            *self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
            EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
        );
        let closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return false;
        }
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut entries = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cursor = entries.as_deref_mut();
        while let Some(entry) = cursor {
            if entry.prompt_id == turn && entry.generation == Some(generation) {
                return self.shared.generation.load(Ordering::SeqCst) == generation
                    && identity.active_turn() == turn;
            }
            if entry.prompt_id == turn && entry.generation.is_none() {
                // No slot is consumed until all unpublished-owner invariants
                // hold. Failure cannot clone a new source or rewrite running.
                if entry.source.source.owner.session_id != identity.session_id()
                    || entry.source.source.owner.executor_id.as_deref()
                        != Some(identity.executor_id())
                    || entry.start_source.as_ref().is_none_or(|source| {
                        Arc::strong_count(source) != 1 || Arc::weak_count(source) != 0
                    })
                    || entry.presentation.as_ref().is_some_and(|presentation| {
                        Arc::strong_count(presentation) != 1
                            || Arc::weak_count(presentation) != 0
                            || presentation
                                .sources
                                .first()
                                .is_none_or(|source| !Arc::ptr_eq(source, &entry.source))
                    })
                {
                    return false;
                }
                let mut source = entry.start_source.take().expect("unstarted source slot");
                let unpublished =
                    Arc::get_mut(&mut source).expect("source not published before start");
                unpublished.source.history_epoch = identity.history_epoch();
                unpublished.generation = generation;
                entry.epoch = identity.history_epoch();
                entry.generation = Some(generation);
                if let Some(presentation) = &mut entry.presentation {
                    Arc::get_mut(presentation)
                        .expect("unpublished completion presentation")
                        .sources[0] = source.clone();
                }
                entry.source = source.clone();
                identity.activate_source(source);
                self.shared.generation.store(generation, Ordering::SeqCst);
                return true;
            }
            cursor = entry.next.as_deref_mut();
        }
        if prepared {
            return false;
        }
        // Native and legacy callers do not accept completion ownership.
        identity.set_turn(turn);
        self.shared.generation.store(generation, Ordering::SeqCst);
        true
    }
    pub fn scoped_turn(&self, turn: &str, generation: u64) -> Self {
        let mut sender = self.clone();
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if matches!(
            policy,
            EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
        ) {
            sender.source = identity.presentation_source.clone();
            sender.invalid_scope = sender.source.as_ref().is_none_or(|source| {
                source.source.owner.turn_id.as_deref() != Some(turn)
                    || source.generation != generation
            });
        } else {
            sender.source = Some(Arc::new(PresentationSource {
                source: identity.source_for_turn(turn),
                generation,
                _hold: None,
            }));
        }
        sender
    }

    pub fn with_policy(self, policy: EventDeliveryPolicy) -> Self {
        match &policy {
            EventDeliveryPolicy::ReliableCompletion(_, admission) => {
                admission.bind_source(EventSourceAccess(Arc::downgrade(&self.shared)))
            }
            EventDeliveryPolicy::ReliablePrepared(budget, admission) => {
                admission.bind_root_source(EventSourceAccess(Arc::downgrade(&self.shared)), budget)
            }
            _ => {}
        }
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
                | EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
        )
    }

    pub(crate) fn has_processing(&self) -> bool {
        matches!(
            &*self
                .shared
                .policy
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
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

    fn check_tool_identity_scope(
        &self,
        identity: &super::event_identity::EventIdentity,
    ) -> Result<(), String> {
        if self.invalid_scope
            || self.source.as_ref().is_some_and(|source| {
                let owner = &source.source.owner;
                source.generation != self.shared.generation.load(Ordering::SeqCst)
                    || source.source.history_epoch > identity.history_epoch()
                    || owner.session_id != identity.session_id()
                    || owner.executor_id.as_deref() != Some(identity.executor_id())
                    || owner.turn_id.as_deref() != Some(identity.active_turn())
            })
        {
            return Err("tool display identity scope is stale".into());
        }
        Ok(())
    }

    pub fn tool_batch_request(
        &self,
        mode: chat::ToolBatchMode,
    ) -> Result<Option<chat::ToolBatchRequest>, String> {
        if !self.is_reliable() {
            return Ok(None);
        }
        self.sample_batch_identity(mode).map(Some)
    }

    pub(crate) fn sample_batch_identity(
        &self,
        mode: chat::ToolBatchMode,
    ) -> Result<chat::ToolBatchRequest, String> {
        let identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.is_reliable() {
            self.check_tool_identity_scope(&identity)?;
        }
        Ok(chat::ToolBatchRequest {
            mode,
            turn_id: identity.active_turn().to_owned(),
            executor_id: identity.executor_id().to_owned(),
            session_id: identity.session_id().to_owned(),
        })
    }

    pub fn finalize_reserved_tool_display_id(
        &self,
        display_id: &str,
        provider_call_id: &str,
        batch_id: &str,
        raw_index: usize,
    ) -> Result<String, String> {
        if !self.is_reliable() {
            return Ok(display_id.to_string());
        }
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.check_tool_identity_scope(&identity)?;
        identity.finalize_reserved_tool_display_id(
            display_id,
            provider_call_id,
            batch_id,
            raw_index,
        )
    }

    pub fn alloc_tool_display_id(&self, provider_call_id: &str) -> Result<String, String> {
        if !self.is_reliable() {
            return Ok(provider_call_id.to_string());
        }
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.check_tool_identity_scope(&identity)?;
        identity.alloc_tool_display_id(provider_call_id)
    }

    /// Return an independent event DTO only after its source strings have a
    /// real owner. The caller carries this reservation into the event channel.
    pub fn display_id(&self, kind: DisplayKind) -> Result<DisplayAllocation, String> {
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.invalid_scope
            || self.source.as_ref().is_some_and(|source| {
                source.source.owner.session_id != identity.session_id()
                    || source.source.owner.executor_id.as_deref() != Some(identity.executor_id())
                    || source.source.owner.turn_id.as_deref() != Some(identity.active_turn())
                    || source.generation != self.shared.generation.load(Ordering::SeqCst)
            })
        {
            return Err("stale display source".into());
        }
        let id = identity.display_id(kind)?;
        let reservation = match &policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => {
                let bytes = std::mem::size_of::<SessionEvent>()
                    .saturating_add(id.capacity())
                    .saturating_add(identity.source_bytes());
                Some(budget.try_reserve(1, bytes).map_err(|_| {
                    self.note_budget_failure();
                    "content budget exceeded".to_owned()
                })?)
            }
            _ => None,
        };
        let generation = self.shared.generation.load(Ordering::SeqCst);
        let captured = identity
            .presentation_source
            .as_ref()
            .filter(|source| {
                source.source.history_epoch == identity.history_epoch()
                    && source.generation == generation
            })
            .cloned();
        let captured = match captured {
            Some(source) => source,
            None => {
                let hold = match &policy {
                    EventDeliveryPolicy::ReliablePrepared(budget, _)
                    | EventDeliveryPolicy::ReliableCompletion(budget, _) => {
                        let bytes = identity.source_bytes().saturating_add(
                            std::mem::size_of::<PresentationSource>()
                                + 2 * std::mem::size_of::<usize>(),
                        );
                        Some(budget.try_reserve(0, bytes).map_err(|_| {
                            self.note_budget_failure();
                            "content budget exceeded".to_owned()
                        })?)
                    }
                    _ => None,
                };
                Arc::new(PresentationSource {
                    source: identity.source(),
                    generation,
                    _hold: hold,
                })
            }
        };
        let source = identity.source();
        let mut sender = self.clone();
        sender.source = Some(captured);
        Ok(DisplayAllocation {
            id,
            source,
            reservation,
            sender,
        })
    }

    /// Claim existing streamed display IDs, but bind only inside the actual
    /// native sample commit. No producer-local ordinal is persisted here.
    pub(crate) fn prepare_native_assistants(
        &self,
        items: &mut [protocol::ConversationItem],
        delivery: AssistantDelivery,
    ) -> Result<Option<protocol::ContentReservation>, String> {
        let policy = self.delivery_policy();
        if matches!(policy, EventDeliveryPolicy::Native) {
            return Ok(None);
        }
        let count = items
            .iter()
            .filter(|item| matches!(item, protocol::ConversationItem::Assistant(_)))
            .count();
        if count == 0 {
            return Ok(None);
        }
        let mut identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.invalid_scope
            || self.source.as_ref().is_some_and(|source| {
                source.source.owner.session_id != identity.session_id()
                    || source.source.owner.executor_id.as_deref() != Some(identity.executor_id())
                    || source.source.owner.turn_id.as_deref() != Some(identity.active_turn())
                    || source.generation != self.shared.generation.load(Ordering::SeqCst)
                    || source.source.history_epoch > identity.history_epoch()
            })
        {
            return Err("stale native display source".into());
        }
        // Simultaneous response/next history copies and encoded metadata are
        // funded before claim allocates source/id copies. General history body
        // snapshot funding remains with its separate container ownership slice.
        let mut opened_text = matches!(delivery, AssistantDelivery::Stream { .. });
        let mut byte_offset = match delivery {
            AssistantDelivery::Stream { byte_offset } => byte_offset,
            _ => 0,
        };
        let shared_stream = opened_text && (count > 1 || byte_offset != 0);
        let bytes = count.saturating_mul(
            identity
                .source_bytes()
                .saturating_mul(if shared_stream { 3 } else { 2 })
                .saturating_add(128)
                .saturating_mul(20)
                .saturating_add(4 * std::mem::size_of::<protocol::NativeAssistantDisplay>()),
        );
        let hold = policy
            .budget()
            .map(|budget| {
                budget
                    .try_reserve(0, bytes)
                    .map_err(|_| "content budget exceeded".to_string())
            })
            .transpose()?;
        if matches!(delivery, AssistantDelivery::TerminalRows) {
            // No streamed prefix owns these messages. Use the normal display
            // allocator for each row and persist exactly the IDs it published.
            drop(identity);
            for item in items {
                if let protocol::ConversationItem::Assistant(a) = item {
                    self.deliver_terminal_row(a)?;
                }
            }
            return Ok(hold);
        }
        let mut first_display = None;
        for item in items {
            if let protocol::ConversationItem::Assistant(a) = item {
                let mut display =
                    identity.claim_native_assistant(std::mem::take(&mut opened_text))?;
                if shared_stream {
                    // A stream may include earlier progress missing from the
                    // terminal packet. Keep the verified byte position so replay
                    // can recover the native row without discarding that progress.
                    let message_id = first_display.get_or_insert_with(|| display.id.clone());
                    display.stream = Some(protocol::AssistantStreamSpan {
                        message_id: message_id.clone(),
                        byte_offset,
                    });
                    byte_offset += a.content.len();
                }
                a.display = Some(display);
            }
        }
        Ok(hold)
    }

    fn deliver_terminal_row(&self, row: &mut protocol::AssistantItem) -> Result<(), String> {
        let DisplayAllocation {
            id,
            source,
            reservation,
            sender,
        } = self.display_id(DisplayKind::Assistant)?;
        // The caller has reserved the native copies. The live copies carry
        // their own funding through the writer, just like streamed deltas.
        row.display = Some(protocol::NativeAssistantDisplay {
            id: id.clone(),
            source: source.clone(),
            fallback: None,
            stream: None,
        });
        if row.content.is_empty() {
            return Ok(());
        }
        let budget_error = || {
            self.note_budget_failure();
            "content budget exceeded".to_string()
        };
        let body = self
            .reserve_content(1, row.content.len())
            .map_err(|_| budget_error())?;
        let send = |event, hold: Option<ContentReservation>| {
            let mut failure = None;
            sender
                .send_with_reservations(event, hold.into_iter().collect(), &mut failure)
                .map_err(|error| match error {
                    SessionSendFailure::Budget => budget_error(),
                    SessionSendFailure::Closed => "session event channel closed".to_string(),
                })
        };
        send(
            SessionEvent::DisplayStarted {
                id,
                kind: DisplayKind::Assistant,
                source,
            },
            reservation,
        )?;
        send(
            SessionEvent::TextDelta {
                text: row.content.clone(),
            },
            body,
        )
    }

    pub(crate) fn native_history_position(&self, next: u64) -> Result<(), String> {
        if self.is_reliable() {
            self.send(SessionEvent::HistoryPosition {
                before_assistant_ordinal: next,
            })
            .map_err(|_| "history boundary delivery failed".to_string())?;
        }
        Ok(())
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

    pub(super) fn turn_stop_log(&self) -> &super::turn_stop::TurnStopLog {
        &self.shared.turn_stop_log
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
        self.send_with_usage_origin(event, None)
    }

    #[allow(clippy::result_large_err)]
    fn send_with_usage_origin(
        &self,
        event: SessionEvent,
        usage_origin: Option<RouteUsageOrigin>,
    ) -> Result<(), SessionSendError> {
        let policy = self.delivery_policy();
        self.send_with_policy(event, usage_origin, &policy)
    }

    fn delivery_policy(&self) -> EventDeliveryPolicy {
        self.shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[allow(clippy::result_large_err)]
    fn send_with_policy(
        &self,
        event: SessionEvent,
        usage_origin: Option<RouteUsageOrigin>,
        policy: &EventDeliveryPolicy,
    ) -> Result<(), SessionSendError> {
        if !matches!(policy, EventDeliveryPolicy::Native) {
            let mut failure = None;
            return self
                .prepare_reliable_with_output_check(
                    event,
                    Vec::new(),
                    None,
                    None,
                    (false, Some(policy)),
                    (None, &mut failure),
                )
                .and_then(|mut prepared| {
                    prepared.usage_origin = usage_origin;
                    prepared.send(&mut failure)
                })
                .map_err(|_| failure.expect("failed event"));
        }
        self.send_native_with_usage_origin(event, usage_origin)
    }

    #[allow(clippy::result_large_err)] // Preserve the original event on failure.
    fn send_native_with_usage_origin(
        &self,
        event: SessionEvent,
        usage_origin: Option<RouteUsageOrigin>,
    ) -> Result<(), SessionSendError> {
        let cost = tool_output_cost(&event);
        if cost > 0 && !self.reserve_tool_output(cost) {
            return Ok(());
        }
        let closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            if cost > 0 {
                self.pending_tool_output_cost
                    .fetch_sub(cost, Ordering::AcqRel);
            }
            return Err(SessionSendError::Closed(event));
        }
        let mut queue = self
            .shared
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let next_native = if usage_origin.is_none() {
            match queue.trailing_native.checked_add(1) {
                Some(next) => Some(next),
                None => {
                    if cost > 0 {
                        self.pending_tool_output_cost
                            .fetch_sub(cost, Ordering::AcqRel);
                    }
                    return Err(SessionSendError::Budget(event));
                }
            }
        } else {
            None
        };
        match self.tx.send(QueuedEvent::new(event, usage_origin, None)) {
            Ok(()) => {
                if let Some(next) = next_native {
                    queue.trailing_native = next;
                }
                Ok(())
            }
            Err(error) => {
                if cost > 0 {
                    self.pending_tool_output_cost
                        .fetch_sub(cost, Ordering::AcqRel);
                }
                Err(SessionSendError::Closed(error.0.into_parts().0))
            }
        }
    }

    #[allow(clippy::result_large_err)] // Preserve the original event on failure.
    pub(crate) fn send_route_window(&self, event: SessionEvent) -> Result<(), SessionSendError> {
        self.send_with_usage_origin(event, Some(RouteUsageOrigin::Window))
    }

    #[cfg(test)]
    #[allow(clippy::result_large_err)] // Preserve the original event on failure.
    pub(crate) fn send_route_usage(
        &self,
        event: SessionEvent,
        context_window: u64,
    ) -> Result<(), SessionSendError> {
        self.send_with_usage_origin(event, Some(RouteUsageOrigin::Usage { context_window }))
    }

    pub(crate) fn reserve_route_outbox(&self) -> Result<Option<RouteOutboxReservation>, ()> {
        let closed = self.shared.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(());
        }
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let outbox = if matches!(policy, EventDeliveryPolicy::Native) {
            None
        } else {
            if !self.acquire_outbox(true, 2, 0) {
                return Err(());
            }
            Some(QueueOutbox {
                shared: Arc::downgrade(&self.shared),
                items: 2,
                bytes: 0,
            })
        };
        Ok(Some(RouteOutboxReservation { policy, outbox }))
    }

    pub(crate) fn prepare_route_refresh(
        &self,
        windows: sampler::ModelWindows,
        used_tokens: Option<u64>,
        cache: CacheUsageSnapshot,
        mut reservation: RouteOutboxReservation,
    ) -> Result<PreparedRouteRefresh, ()> {
        let mut prepare = |event, origin| {
            let mut prepared = if let Some(outbox) = &mut reservation.outbox {
                let mut failure = None;
                let prepared = self
                    .prepare_reliable_with_output_check(
                        event,
                        Vec::new(),
                        None,
                        None,
                        (true, Some(&reservation.policy)),
                        (None, &mut failure),
                    )
                    .map_err(|_| ())?;
                outbox.items -= 1;
                prepared
            } else {
                PreparedSessionEvent {
                    sender: self.clone(),
                    event: Some(event),
                    inflight: None,
                    usage_origin: None,
                }
            };
            prepared.usage_origin = Some(origin);
            Ok::<_, ()>(prepared)
        };
        let window = prepare(
            SessionEvent::ModelWindows {
                context_window: windows.context_window,
                context_window_known: windows.context_window_known,
                max_completion_tokens: windows.max_completion_tokens,
            },
            RouteUsageOrigin::Window,
        )?;
        let usage = prepare(
            cache.event_for_display(used_tokens),
            RouteUsageOrigin::Usage {
                context_window: windows.context_window,
            },
        )?;
        let closed = self
            .shared
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *closed || !self.delivery_policy().same_policy(&reservation.policy) {
            return Err(());
        }
        Ok(PreparedRouteRefresh {
            window,
            usage,
            policy: reservation.policy,
            windows,
        })
    }

    #[allow(clippy::result_large_err)] // Preserve the original event on failure.
    pub(crate) fn send_route_reserved(
        &self,
        event: SessionEvent,
        origin: Option<RouteUsageOrigin>,
        reservation: &mut Option<RouteOutboxReservation>,
    ) -> Result<(), SessionSendError> {
        let policy = self.delivery_policy();
        if reservation
            .as_ref()
            .is_some_and(|held| !held.policy.same_policy(&policy))
        {
            // The original reservation belongs to a different delivery policy.
            // Release its unused slots before attempting the current policy.
            drop(reservation.take());
            return self.send_with_policy(event, origin, &policy);
        }
        let Some(reservation) = reservation.as_mut() else {
            return self.send_with_policy(event, origin, &policy);
        };
        // Route window and usage are zero-byte control events; no unrelated
        // sender can take the two already-owned item slots.
        let Some(outbox) = reservation.outbox.as_mut() else {
            return self.send_native_with_usage_origin(event, origin);
        };
        if outbox.items == 0 || event_payload_bytes(&event) != 0 {
            return Err(SessionSendError::Budget(event));
        }
        let mut failure = None;
        let mut prepared = self
            .prepare_reliable_with_output_check(
                event,
                Vec::new(),
                None,
                None,
                (true, Some(&reservation.policy)),
                (None, &mut failure),
            )
            .map_err(|_| failure.take().expect("failed event"))?;
        outbox.items -= 1;
        prepared.usage_origin = origin;
        prepared
            .send(&mut failure)
            .map_err(|_| failure.expect("failed event"))
    }

    pub(crate) fn send_with_reservations(
        &self,
        event: SessionEvent,
        reservations: Vec<ContentReservation>,
        failure: &mut Option<SessionSendError>,
    ) -> Result<(), SessionSendFailure> {
        let policy = self.delivery_policy();
        if !matches!(policy, EventDeliveryPolicy::Native) {
            return self
                .prepare_reliable_with_output_check(
                    event,
                    reservations,
                    None,
                    None,
                    (false, Some(&policy)),
                    (None, failure),
                )?
                .send(failure);
        }
        self.send_native_with_usage_origin(event, None)
            .map_err(|error| error.store(failure))
    }

    pub(crate) fn send_reliable_output(
        &self,
        event: SessionEvent,
        pinned: Option<&ContentReservation>,
        own_sent_bytes: usize,
    ) -> (Result<(), SessionSendError>, bool) {
        let policy = self.delivery_policy();
        let Some(pinned) = pinned.filter(|_| !matches!(policy, EventDeliveryPolicy::Native)) else {
            return (self.send_with_policy(event, None, &policy), false);
        };
        let mut check = OutputBudgetCheck {
            pinned: Some(pinned),
            own_sent_bytes,
            cannot_fit: false,
        };
        let mut failure = None;
        let result = self
            .prepare_reliable_with_output_check(
                event,
                Vec::new(),
                None,
                None,
                (false, Some(&policy)),
                (Some(&mut check), &mut failure),
            )
            .and_then(|prepared| prepared.send(&mut failure))
            .map_err(|_| failure.expect("failed event"));
        (result, check.cannot_fit)
    }

    pub(crate) fn send_reliable_tool_finished(
        &self,
        event: SessionEvent,
    ) -> (Result<(), SessionSendError>, bool) {
        let policy = self.delivery_policy();
        if !matches!(policy, EventDeliveryPolicy::ReliablePrepared(_, _)) {
            return (self.send_with_policy(event, None, &policy), false);
        }
        let mut check = OutputBudgetCheck {
            pinned: None,
            own_sent_bytes: 0,
            cannot_fit: false,
        };
        let mut failure = None;
        let result = self
            .prepare_reliable_with_output_check(
                event,
                Vec::new(),
                None,
                None,
                (false, Some(&policy)),
                (Some(&mut check), &mut failure),
            )
            .and_then(|prepared| prepared.send(&mut failure))
            .map_err(|_| failure.expect("failed event"));
        (result, check.cannot_fit)
    }

    /// Prepare an exact turn-start event without publishing a future turn to
    /// other producers. Its provisional source is independently funded and has
    /// the final owner/generation; only its epoch is rebound after commit.
    pub(crate) fn prepare_turn_start(
        &self,
        prompt_id: &str,
        generation: u64,
        event: SessionEvent,
        failure: &mut Option<SessionSendError>,
    ) -> Result<PreparedSessionEvent, SessionSendFailure> {
        let policy = self.delivery_policy();
        if matches!(policy, EventDeliveryPolicy::Native) {
            return Ok(PreparedSessionEvent {
                sender: self.clone(),
                event: Some(event),
                inflight: None,
                usage_origin: None,
            });
        }
        let mut source = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .source_for_turn(prompt_id);
        // Bound decimal epoch serialization for child fanout even when the
        // eventual commit crosses a digit boundary or advances more than once.
        source.history_epoch = u64::MAX;
        let hold = match &policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => {
                let bytes = PresentationSource::bytes(&source).saturating_add(
                    std::mem::size_of::<PresentationSource>() + 2 * std::mem::size_of::<usize>(),
                );
                match budget.try_reserve(0, bytes) {
                    Ok(hold) => Some(hold),
                    Err(_) => return Err(SessionSendError::Budget(event).store(failure)),
                }
            }
            _ => None,
        };
        let mut provisional = self.clone();
        provisional.source = Some(Arc::new(PresentationSource {
            source,
            generation,
            _hold: hold,
        }));
        provisional.invalid_scope = false;
        provisional.prepare_reliable_with_output_check(
            event,
            Vec::new(),
            None,
            None,
            (false, Some(&policy)),
            (None, failure),
        )
    }

    /// Reserve a notification before the operation's durable commit. Its Drop
    /// returns the uncommitted outbox slot and source/processing owners.
    pub(crate) fn prepare_event(
        &self,
        event: SessionEvent,
        failure: &mut Option<SessionSendError>,
    ) -> Result<PreparedSessionEvent, SessionSendFailure> {
        let policy = self.delivery_policy();
        if !matches!(policy, EventDeliveryPolicy::Native) {
            self.prepare_reliable_with_output_check(
                event,
                Vec::new(),
                None,
                None,
                (false, Some(&policy)),
                (None, failure),
            )
        } else {
            Ok(PreparedSessionEvent {
                sender: self.clone(),
                event: Some(event),
                inflight: None,
                usage_origin: None,
            })
        }
    }

    pub(crate) fn prepare_event_reserved(
        &self,
        event: SessionEvent,
        source: Option<ContentReservation>,
        failure: &mut Option<SessionSendError>,
    ) -> Result<PreparedSessionEvent, SessionSendFailure> {
        let policy = self.delivery_policy();
        if !matches!(policy, EventDeliveryPolicy::Native) {
            self.prepare_reliable_with_output_check(
                event,
                source.into_iter().collect(),
                None,
                None,
                (false, Some(&policy)),
                (None, failure),
            )
        } else {
            Ok(PreparedSessionEvent {
                sender: self.clone(),
                event: Some(event),
                inflight: None,
                usage_origin: None,
            })
        }
    }

    fn prepare_reliable(
        &self,
        event: SessionEvent,
        carried: Vec<ContentReservation>,
        inherited_workspace: Option<Arc<protocol::ContentWorkspace>>,
        inherited_presentation: Option<Arc<super::EventPresentation>>,
        prepaid_outbox: bool,
        failure: &mut Option<SessionSendError>,
    ) -> Result<PreparedSessionEvent, SessionSendFailure> {
        let policy = self.delivery_policy();
        if matches!(policy, EventDeliveryPolicy::Native) {
            return Err(SessionSendError::Budget(event).store(failure));
        }
        self.prepare_reliable_with_output_check(
            event,
            carried,
            inherited_workspace,
            inherited_presentation,
            (prepaid_outbox, Some(&policy)),
            (None, failure),
        )
    }

    fn prepare_reliable_with_output_check(
        &self,
        mut event: SessionEvent,
        carried: Vec<ContentReservation>,
        inherited_workspace: Option<Arc<protocol::ContentWorkspace>>,
        inherited_presentation: Option<Arc<super::EventPresentation>>,
        (prepaid_outbox, policy_override): (bool, Option<&EventDeliveryPolicy>),
        (mut output_check, failure): (
            Option<&mut OutputBudgetCheck<'_>>,
            &mut Option<SessionSendError>,
        ),
    ) -> Result<PreparedSessionEvent, SessionSendFailure> {
        // The provider can borrow manager state or read one bounded metadata
        // file. It runs before every delivery/retained/completion lock.
        let policy = policy_override.cloned().unwrap_or_else(|| {
            self.shared
                .policy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        });
        if self.invalid_scope {
            return Err(SessionSendError::Budget(event).store(failure));
        }
        let mut captured_source = self.source.clone();
        if let SessionEvent::TurnEnded { prompt_id, .. }
        | SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } = &event
        {
            let before_start = matches!(event, SessionEvent::PromptCompletedBeforeStart { .. });
            let generation = self.source.as_ref().map_or_else(
                || self.shared.generation.load(Ordering::SeqCst),
                |source| source.generation,
            );
            let entries = self
                .shared
                .completions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut cursor = entries.as_deref();
            while let Some(entry) = cursor {
                if entry.prompt_id == *prompt_id
                    && entry.generation == if before_start { None } else { Some(generation) }
                    && (before_start
                        || self.source.as_ref().is_none_or(|source| {
                            source.source.owner.turn_id.as_deref() == Some(prompt_id)
                        }))
                {
                    captured_source = Some(entry.source.clone());
                    break;
                }
                cursor = entry.next.as_deref();
            }
        } else if let Some(source) = &captured_source {
            // A rewrite within this same running operation changes future
            // displays, never its already accepted completion slot. A worker
            // from another generation keeps its original frozen source.
            let identity = self
                .shared
                .identity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let allocated_display = match &event {
                SessionEvent::DisplayStarted { source: dto, .. }
                | SessionEvent::CompactionStarted { source: dto, .. } => dto == &source.source,
                _ => false,
            };
            if !allocated_display
                && source.source.history_epoch != identity.history_epoch()
                && source.source.owner.session_id == identity.session_id()
                && source.source.owner.executor_id.as_deref() == Some(identity.executor_id())
                && source.source.owner.turn_id.as_deref() == Some(identity.active_turn())
                && source.generation == self.shared.generation.load(Ordering::SeqCst)
            {
                captured_source = None;
            }
        }
        let inherited_source = inherited_presentation.as_ref().and_then(|presentation| {
            let identity = self
                .shared
                .identity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            presentation
                .sources
                .iter()
                .chain(presentation.root_source.iter())
                .find(|source| {
                    source.source.owner.session_id == identity.session_id()
                        && source.source.owner.executor_id.as_deref()
                            == Some(identity.executor_id())
                })
                .cloned()
        });
        if inherited_source.is_some() {
            captured_source = inherited_source;
        }
        if captured_source.is_none() {
            let identity = self
                .shared
                .identity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            captured_source = identity
                .presentation_source
                .as_ref()
                .filter(|source| {
                    source.source.history_epoch == identity.history_epoch()
                        && source.generation == self.shared.generation.load(Ordering::SeqCst)
                })
                .cloned();
        }
        if captured_source.is_none() {
            match &policy {
                EventDeliveryPolicy::ReliablePrepared(budget, _)
                | EventDeliveryPolicy::ReliableCompletion(budget, _)
                    if !(event_is_control(&event) && event_payload_bytes(&event) == 0) =>
                {
                    captured_source =
                        match EventSourceAccess(Arc::downgrade(&self.shared)).snapshot(budget) {
                            Ok(source) => Some(source),
                            Err(()) => return Err(SessionSendError::Budget(event).store(failure)),
                        };
                }
                EventDeliveryPolicy::Reliable(_) => {
                    let identity = self
                        .shared
                        .identity
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    captured_source = Some(Arc::new(PresentationSource {
                        source: identity.source(),
                        generation: self.shared.generation.load(Ordering::SeqCst),
                        _hold: None,
                    }));
                }
                _ => {}
            }
        }
        if let (
            Some(source),
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _),
        ) = (&captured_source, &policy)
        {
            if !source.belongs_to(budget) {
                if source._hold.is_some() {
                    return Err(SessionSendError::Budget(event).store(failure));
                }
                let bytes = PresentationSource::bytes(&source.source).saturating_add(
                    std::mem::size_of::<PresentationSource>() + 2 * std::mem::size_of::<usize>(),
                );
                let Ok(hold) = budget.try_reserve(0, bytes) else {
                    return Err(SessionSendError::Budget(event).store(failure));
                };
                captured_source = Some(Arc::new(PresentationSource {
                    source: source.source.clone(),
                    generation: source.generation,
                    _hold: Some(hold),
                }));
            }
        }
        let mut prepared_child = None;
        if inherited_workspace.is_none()
            && !matches!(
                event,
                SessionEvent::TurnEnded { .. } | SessionEvent::PromptCompletedBeforeStart { .. }
            )
        {
            if let EventDeliveryPolicy::ReliableCompletion(_, admission) = &policy {
                if crate::subagents::manager::mirrored_child_event(&event) {
                    let Some(snapshot) = &captured_source else {
                        return Err(SessionSendError::Budget(event).store(failure));
                    };
                    prepared_child = match admission.prepare(&event, snapshot) {
                        Ok(claim) => claim,
                        Err(()) => return Err(SessionSendError::Budget(event).store(failure)),
                    };
                }
            }
        }
        let mut presentation = if inherited_presentation.is_some() {
            inherited_presentation
        } else if let Some(claim) = &prepared_child {
            claim.presentation.clone()
        } else if let EventDeliveryPolicy::ReliablePrepared(_, admission) = &policy {
            match protocol::with_content_workspace_sync(inherited_workspace.as_ref(), || {
                admission.prepare_presentation(&event)
            }) {
                Ok(presentation) => presentation,
                Err(()) => return Err(SessionSendError::Budget(event).store(failure)),
            }
        } else {
            None
        };
        // Sending and charging one event are one operation relative to recv/drop.
        let closed = self
            .shared
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *closed {
            return Err(SessionSendError::Closed(event).store(failure));
        }
        if inherited_workspace.as_ref().is_some_and(|workspace| {
            policy
                .budget()
                .is_none_or(|budget| !workspace.belongs_to(budget))
        }) {
            return Err(SessionSendError::Budget(event).store(failure));
        }
        let control = event_is_control(&event);
        let source = captured_source;
        let completion = if let SessionEvent::TurnEnded { prompt_id, .. }
        | SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } = &event
        {
            let mut entries = self
                .shared
                .completions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut cursor = entries.as_deref();
            let mut id = None;
            while let Some(entry) = cursor {
                if entry.prompt_id == *prompt_id
                    && source
                        .as_ref()
                        .is_some_and(|source| entry.epoch == source.source.history_epoch)
                    && entry.generation
                        == if matches!(event, SessionEvent::PromptCompletedBeforeStart { .. }) {
                            None
                        } else {
                            source.as_ref().map(|source| source.generation)
                        }
                    && (matches!(event, SessionEvent::PromptCompletedBeforeStart { .. })
                        || source.as_ref().is_some_and(|source| {
                            source.source.owner.turn_id.as_deref() == Some(prompt_id.as_str())
                        }))
                {
                    id = Some(entry.id);
                    break;
                }
                cursor = entry.next.as_deref();
            }
            id.and_then(|id| remove_completion(&mut entries, id))
                .map(|entry| CompletionLease {
                    shared: Arc::downgrade(&self.shared),
                    entry: Some(entry),
                    committed: false,
                })
        } else {
            None
        };
        if completion.is_none()
            && matches!(&event, SessionEvent::TurnEnded { .. })
            && matches!(
                &policy,
                EventDeliveryPolicy::ReliablePrepared(_, _)
                    | EventDeliveryPolicy::ReliableCompletion(_, _)
            )
        {
            return Err(SessionSendError::Budget(event).store(failure));
        }
        if let Some(lease) = &completion {
            let entry = lease.entry.as_ref().expect("completion owner");
            let workspace = &entry.workspace;
            if entry.presentation.is_some() {
                presentation = entry.presentation.clone();
            }
            let terminal_bytes = |event: &SessionEvent| match &policy {
                EventDeliveryPolicy::ReliablePrepared(_, admission) => {
                    Ok(admission.terminal_bytes(event))
                }
                EventDeliveryPolicy::ReliableCompletion(_, admission) => admission.terminal_bytes(
                    event,
                    workspace,
                    entry
                        .presentation
                        .as_deref()
                        .expect("child completion presentation"),
                ),
                _ => Ok(0),
            };
            let ensure_terminal = |event: &SessionEvent| {
                terminal_bytes(event).and_then(|bytes| {
                    workspace.ensure_available(bytes.saturating_add(event_payload_bytes(event)))
                })
            };
            if ensure_terminal(&event).is_err() {
                // The optional projection must be dropped before shortening
                // the business error. Return the original outcome for retry.
                if matches!(
                    &event,
                    SessionEvent::TurnEnded {
                        report: Some(_),
                        ..
                    }
                ) {
                    return Err(SessionSendError::Budget(event).store(failure));
                }
                match &mut event {
                    SessionEvent::TurnEnded {
                        outcome: TurnOutcome::Error { message },
                        ..
                    }
                    | SessionEvent::PromptCompletedBeforeStart {
                        outcome: TurnOutcome::Error { message },
                        ..
                    } => {
                        *message = super::processing::COMPLETION_RESOURCE_ERROR.to_owned();
                    }
                    SessionEvent::TurnEnded {
                        outcome: TurnOutcome::RejectedInteraction { message, .. },
                        ..
                    } => {
                        *message = super::processing::COMPLETION_RESOURCE_ERROR.to_owned();
                    }
                    _ => return Err(SessionSendError::Budget(event).store(failure)),
                }
                if ensure_terminal(&event).is_err() {
                    return Err(SessionSendError::Budget(event).store(failure));
                }
            }
        }
        let bytes = if matches!(policy, EventDeliveryPolicy::Reliable(_)) {
            legacy_event_payload_bytes(&event)
        } else {
            event_payload_bytes(&event)
        };
        let reservations = if !carried.is_empty() {
            carried
        } else if let Some(lease) = &completion {
            match lease
                .entry
                .as_ref()
                .expect("completion owner")
                .workspace
                .take(1, bytes)
            {
                Ok(guard) => vec![guard],
                Err(_) => return Err(SessionSendError::Budget(event).store(failure)),
            }
        } else if control && bytes == 0 {
            Vec::new()
        } else if let Some(budget) = policy.budget() {
            match budget.try_reserve(1, bytes) {
                Ok(reservation) => vec![reservation],
                Err(_) => return Err(SessionSendError::Budget(event).store(failure)),
            }
        } else {
            Vec::new()
        };
        let processing = if let Some(claim) = prepared_child {
            Some(claim)
        } else if let Some(workspace) = inherited_workspace {
            Some(super::processing::ProcessingClaim {
                admission: None,
                growth: 0,
                workspace,
                _metadata: None,
                completion: None,
                presentation,
            })
        } else if let Some(completion) = completion {
            Some(super::processing::ProcessingClaim {
                admission: None,
                growth: 0,
                workspace: completion
                    .entry
                    .as_ref()
                    .expect("completion owner")
                    .workspace
                    .clone(),
                _metadata: None,
                completion: Some(completion),
                presentation,
            })
        } else if matches!(
            event,
            SessionEvent::Stopped { .. }
                | SessionEvent::ForkBarrier { .. }
                | SessionEvent::OutputBarrier { .. }
                | SessionEvent::HistoryPosition { .. }
                | SessionEvent::PromptCompletedBeforeStart { .. }
        ) {
            None
        } else {
            match &policy {
                EventDeliveryPolicy::ReliablePrepared(budget, admission) => {
                    match admission.prepare_source(&event, presentation, source.as_deref()) {
                        Ok(claim) => claim,
                        Err(admission_failure) => {
                            if let Some(check) = output_check.as_mut() {
                                // Earlier claims can change the estimate even
                                // when their predicted growth is zero. Wait
                                // for all of them before classifying this
                                // observer's own unavoidable reservation.
                                let (own_bytes, own_items, belongs) = match check.pinned {
                                    Some(pinned) => {
                                        let own_retained = check
                                            .own_sent_bytes
                                            .min(admission_failure.retained_bytes);
                                        (
                                            pinned.bytes().saturating_add(own_retained),
                                            pinned.items(),
                                            pinned.belongs_to(budget),
                                        )
                                    }
                                    None => (0, 0, true),
                                };
                                check.cannot_fit = admission_failure.pending_growth == 0
                                    && admission_failure.pending_claims == 0
                                    && belongs
                                    && (own_bytes
                                        .saturating_add(admission_failure.error.requested_bytes)
                                        > admission_failure.error.max_bytes
                                        || own_items.saturating_add(
                                            admission_failure.error.requested_items,
                                        ) > admission_failure.error.max_items);
                            }
                            return Err(SessionSendError::Budget(event).store(failure));
                        }
                    }
                }
                _ => None,
            }
        };
        let uses_local_outbox = processing
            .as_ref()
            .and_then(|claim| claim.completion.as_ref())
            .and_then(|lease| lease.entry.as_ref())
            .and_then(|entry| entry.local_outbox.as_ref())
            .is_some_and(|outbox| bytes <= outbox.bytes);
        debug_assert!(!uses_local_outbox || control && !prepaid_outbox);
        if !prepaid_outbox && !uses_local_outbox && !self.acquire_outbox(control, 1, bytes) {
            return Err(SessionSendError::Budget(event).store(failure));
        }
        Ok(PreparedSessionEvent {
            sender: self.clone(),
            event: Some(event),
            usage_origin: None,
            inflight: Some(Inflight {
                source,
                reservations,
                processing,
                preceding_native: 0,
                outbox_bytes: bytes,
                uses_local_outbox,
            }),
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub(crate) fn queue_budget(&self) -> Option<EventBudget> {
        match &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()) {
            EventDeliveryPolicy::ReliablePrepared(b, _)
            | EventDeliveryPolicy::ReliableCompletion(b, _) => Some(b.clone()),
            _ => None,
        }
    }

    pub(crate) fn prepare_queue_funding(
        &self,
        current: Option<&QueueFunding>,
        sample: &SessionEvent,
        slots: usize,
        owner_bytes: usize,
    ) -> Result<Option<PreparedQueueFunding>, ()> {
        if *self.shared.closed.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(());
        }
        let policy = self.delivery_policy();
        let budget = match &policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => budget.clone(),
            _ => return Ok(None),
        };
        let bytes = event_payload_bytes(sample);
        let processing = match &policy {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => {
                admission.queue_allocation_bytes(sample)
            }
            _ => 0,
        };
        let identity = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let source = match sample {
            SessionEvent::PromptQueueState {
                running_prompt_id: Some(id),
                ..
            } => identity
                .source_bytes_for_turn(id)
                .max(identity.source_bytes()),
            _ => identity.source_bytes(),
        }
        .saturating_add(
            std::mem::size_of::<PresentationSource>() + 2 * std::mem::size_of::<usize>(),
        );
        drop(identity);
        let workspace = match current {
            Some(current) if current.workspace.belongs_to(&budget) => current.workspace.clone(),
            Some(_) => return Err(()),
            None => protocol::ContentWorkspace::reserve(&budget, 0).map_err(|_| ())?,
        };
        let extra = workspace
            .prepare_capacity(
                slots,
                slots
                    .saturating_mul(bytes.saturating_add(processing).saturating_add(source))
                    .saturating_add(owner_bytes),
            )
            .map_err(|_| ())?;
        let extra_items = slots.saturating_sub(current.map_or(0, |f| f.outbox.items));
        let extra_bytes = slots
            .saturating_mul(bytes)
            .saturating_sub(current.map_or(0, |f| f.outbox.bytes));
        if !self.acquire_outbox(false, extra_items, extra_bytes) {
            return Err(());
        }
        Ok(Some(PreparedQueueFunding {
            workspace,
            extra: Some(extra),
            presupplied_items: 0,
            presupplied_bytes: 0,
            outbox: Some(QueueOutbox {
                shared: Arc::downgrade(&self.shared),
                items: extra_items,
                bytes: extra_bytes,
            }),
        }))
    }

    pub(crate) fn prepare_queued_notice(
        &self,
        event: SessionEvent,
        source_bytes: usize,
        current: &mut Option<QueueFunding>,
        prepared_funding: &mut Option<PreparedQueueFunding>,
    ) -> Result<PreparedQueuedNotice, ()> {
        let Some(prep) = prepared_funding.as_mut() else {
            return Ok(PreparedQueuedNotice::Direct {
                event: Box::new(event),
            });
        };
        if let Some(extra) = prep.extra.take() {
            prep.presupplied_items = extra.items();
            prep.presupplied_bytes = extra.bytes();
            prep.workspace.supply(extra);
        }
        let prep_outbox = prep.outbox.as_mut().expect("prepared queue outbox");
        let bytes = event_payload_bytes(&event);
        let cur_items = current.as_ref().map_or(0, |c| c.outbox.items);
        let cur_bytes = current.as_ref().map_or(0, |c| c.outbox.bytes);
        if prep_outbox.items.saturating_add(cur_items) == 0
            || prep_outbox.bytes.saturating_add(cur_bytes) < bytes
        {
            return Err(());
        }
        let source = prep.workspace.take(1, source_bytes).map_err(|_| ())?;
        let mut failure = None;
        let prepared = protocol::with_content_workspace_sync(Some(&prep.workspace), || {
            self.prepare_reliable(event, vec![source], None, None, true, &mut failure)
        })
        .map_err(|_| ())?;
        let from_prep_items = 1usize.min(prep_outbox.items);
        let from_current_items = 1usize - from_prep_items;
        let from_prep_bytes = bytes.min(prep_outbox.bytes);
        let from_current_bytes = bytes - from_prep_bytes;
        prep_outbox.items -= from_prep_items;
        prep_outbox.bytes -= from_prep_bytes;
        if let Some(cur) = current.as_mut() {
            cur.outbox.items -= from_current_items;
            cur.outbox.bytes -= from_current_bytes;
        }
        Ok(PreparedQueuedNotice::Prepaid {
            prepared: Box::new(prepared),
            from_current_items,
            from_current_bytes,
        })
    }

    pub(crate) fn send_queue_prepaid(
        &self,
        event: SessionEvent,
        source: ContentReservation,
        funding: &mut QueueFunding,
        failure: &mut Option<SessionSendError>,
    ) -> Result<(), SessionSendFailure> {
        let bytes = event_payload_bytes(&event);
        if funding.outbox.items == 0 || funding.outbox.bytes < bytes {
            return Err(SessionSendError::Budget(event).store(failure));
        }
        // The prepared event owns this slot after success; rollback leaves the
        // actor's future obligation intact when preparation fails.
        let prepared = protocol::with_content_workspace_sync(Some(&funding.workspace), || {
            self.prepare_reliable(event, vec![source], None, None, true, failure)
        })?;
        funding.outbox.items -= 1;
        funding.outbox.bytes -= bytes;
        prepared.send(failure)
    }

    pub(crate) fn budget(&self) -> Option<EventBudget> {
        match &*self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            EventDeliveryPolicy::Reliable(budget)
            | EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => Some(Arc::clone(budget)),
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
    pub(super) fn subscribe_report(&self, id: &str, tx: tokio::sync::oneshot::Sender<TurnReport>) {
        let mut pending = self
            .shared
            .reports
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        pending.retain(|_, list| {
            list.retain(|s| !s.is_closed());
            !list.is_empty()
        });
        if self.tx.strong_count() > 0 {
            pending.entry(id.into()).or_default().push(tx);
        }
    }
    pub(super) fn note_worker_panic(&self, generation: u64) {
        self.shared
            .turn_stop_log
            .observe(generation, super::turn_stop::Evidence::Panic);
    }

    pub(crate) fn publish_effective_permission_if_changed(
        &self,
        executor_session_id: &str,
        workspace: Option<&protocol::WorkspaceIdentity>,
        configured_mode: super::PermissionMode,
        trust: crate::host::WorkspaceTrust,
    ) -> super::PermissionMode {
        let Some(tx) = self.tx.upgrade() else {
            return configured_mode.effective_for_trust(trust);
        };
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let source = match policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => {
                let Some(snapshot) = EventSourceAccess(Arc::downgrade(&self.shared))
                    .snapshot(&budget)
                    .ok()
                else {
                    return configured_mode.effective_for_trust(trust);
                };
                Some(snapshot)
            }
            _ => None,
        };
        let sender = SessionEventSender {
            source,
            invalid_scope: false,
            tx,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: self.shared.clone(),
        };
        sender.publish_effective_permission_if_changed(
            executor_session_id,
            workspace,
            configured_mode,
            trust,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn frozen_test_sender(&self) -> Option<SessionEventSender> {
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let source = match policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => {
                EventSourceAccess(Arc::downgrade(&self.shared))
                    .snapshot(&budget)
                    .ok()?
            }
            _ => Arc::new(PresentationSource {
                source: self
                    .shared
                    .identity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .source(),
                generation: self.shared.generation.load(Ordering::SeqCst),
                _hold: None,
            }),
        };
        Some(SessionEventSender {
            source: Some(source),
            invalid_scope: false,
            tx: self.tx.upgrade()?,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: self.shared.clone(),
        })
    }

    pub(crate) fn budget(&self) -> Option<EventBudget> {
        self.shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .budget()
            .cloned()
    }

    pub(crate) fn set_presentation_root(
        &self,
        path: &std::path::Path,
        native: &str,
    ) -> Result<(), ()> {
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match policy {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => {
                admission.set_presentation_root(path, native)
            }
            _ => Ok(()),
        }
    }
    pub(crate) fn presentation_root(&self) -> Option<Arc<super::processing::PresentationRoot>> {
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match policy {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => admission.presentation_root(),
            EventDeliveryPolicy::ReliableCompletion(_, admission) => admission.presentation_root(),
            _ => None,
        }
    }
    pub(crate) fn set_presentation_provider<F>(&self, provider: F)
    where
        F: Fn(
                &SessionEvent,
                Option<&super::EventPresentation>,
            ) -> Result<Option<Arc<super::EventPresentation>>, ()>
            + Send
            + Sync
            + 'static,
    {
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match policy {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => {
                admission.set_presentation_provider(provider)
            }
            EventDeliveryPolicy::ReliableCompletion(_, admission) => {
                admission.set_presentation_provider(provider)
            }
            _ => {}
        }
    }
    pub(crate) fn has_processing(&self) -> bool {
        matches!(
            &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
            EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
        )
    }
    pub(crate) fn processing_admission(&self) -> Option<Arc<super::EventProcessingAdmission>> {
        match &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()) {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => Some(admission.clone()),
            EventDeliveryPolicy::ReliableCompletion(_, admission) => {
                Some(admission.processing_admission())
            }
            _ => None,
        }
    }

    pub(crate) fn send_prepaid_with_presentation(
        &self,
        event: SessionEvent,
        workspace: Arc<protocol::ContentWorkspace>,
        source: ContentReservation,
        presentation: Option<Arc<super::EventPresentation>>,
        source_snapshot: Option<Arc<PresentationSource>>,
        failure: &mut Option<SessionSendError>,
    ) -> Result<(), SessionSendFailure> {
        let Some(tx) = self.tx.upgrade() else {
            return Err(SessionSendError::Closed(event).store(failure));
        };
        let sender = SessionEventSender {
            source: source_snapshot,
            invalid_scope: false,
            tx,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: self.shared.clone(),
        };
        sender
            .prepare_reliable(
                event,
                vec![source],
                Some(workspace),
                presentation,
                false,
                failure,
            )?
            .send(failure)
    }

    pub(crate) fn pending_content_bytes(&self) -> usize {
        self.shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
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
            invalid_scope: false,
            tx,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: Arc::clone(&self.shared),
        }
        .send(event)
    }
}

impl SessionEventReceiver {
    /// A child supervisor is the only forwarder of this receiver's queued
    /// events. Items still queued when it drops were never forwarded.
    pub(crate) fn discard_unforwarded_child_terminals_on_drop(&mut self) {
        self.discard_unforwarded_child_terminals = true;
    }

    pub fn processing_source(
        &self,
        token: Option<EventWriteToken>,
    ) -> Option<Arc<PresentationSource>> {
        let token = token?;
        self.pending_content
            .iter()
            .find(|entry| entry.0 == token)?
            .3
            .clone()
    }

    pub fn last_source(&self) -> Option<Arc<PresentationSource>> {
        self.last_source.clone()
    }

    #[doc(hidden)]
    pub fn last_usage_origin(&self) -> Option<RouteUsageOrigin> {
        self.last_usage_origin
    }

    pub async fn recv(&mut self) -> Option<SessionEvent> {
        let (event, usage_origin, inline) = self.rx.recv().await?.into_parts();
        self.last_usage_origin = usage_origin;
        self.detach_content(&event, inline);
        Some(event)
    }

    /// Capture a finite prefix for a nonblocking drain. Events published
    /// afterwards cannot extend a caller's acknowledgement deadline.
    pub fn queued_len(&self) -> usize {
        self.rx.len()
    }

    pub fn try_recv(&mut self) -> Result<SessionEvent, mpsc::error::TryRecvError> {
        let (event, usage_origin, inline) = self.rx.try_recv()?.into_parts();
        self.last_usage_origin = usage_origin;
        self.detach_content(&event, inline);
        Ok(event)
    }

    /// Release the oldest dequeued event after its bytes are written. Sequential
    /// Native/child consumers retain this API. Consumers that acknowledge out of
    /// dequeue order must use `finish_write_token` instead.
    pub fn finish_write(&mut self) {
        if let Some(entry) = self.pending_content.pop_front() {
            let token = entry.0;
            let admission = entry.2.as_ref().and_then(|claim| claim.admission.clone());
            drop(entry);
            if self.last_write_token == Some(token)
                && matches!(
                    *self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
                    EventDeliveryPolicy::ReliablePrepared(_, _)
                        | EventDeliveryPolicy::ReliableCompletion(_, _)
                )
            {
                self.last_source = None;
            }
            if let Some(admission) = admission {
                admission.notify_output_capacity();
            }
        }
    }

    pub fn processing_workspace(
        &self,
        token: Option<EventWriteToken>,
    ) -> Option<Arc<protocol::ContentWorkspace>> {
        let token = token?;
        self.pending_content
            .iter()
            .find(|entry| entry.0 == token)?
            .2
            .as_ref()
            .map(|claim| claim.workspace.clone())
    }

    pub fn processing_presentation(
        &self,
        token: Option<EventWriteToken>,
    ) -> Option<Arc<super::EventPresentation>> {
        let token = token?;
        self.pending_content
            .iter()
            .find(|entry| entry.0 == token)?
            .2
            .as_ref()?
            .presentation
            .clone()
    }

    pub fn processing_admission(&self) -> Option<Arc<super::EventProcessingAdmission>> {
        match &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()) {
            EventDeliveryPolicy::ReliablePrepared(_, admission) => Some(admission.clone()),
            EventDeliveryPolicy::ReliableCompletion(_, admission) => {
                Some(admission.processing_admission())
            }
            _ => None,
        }
    }

    pub fn last_write_token(&self) -> Option<EventWriteToken> {
        self.last_write_token
    }

    /// True only when this event has a tracked lease and every earlier
    /// dequeued event has already released its own lease.
    pub fn confirmed_prefix_before(&self, token: Option<EventWriteToken>) -> bool {
        match (token, self.pending_content.front()) {
            (Some(token), Some((first, ..))) => token == *first,
            _ => false,
        }
    }

    /// Confirm only this event, independent of dequeue order. Repeated or
    /// foreign tokens do not release another event's reservation.
    pub fn finish_write_token(&mut self, token: EventWriteToken) {
        if let Some(index) = self
            .pending_content
            .iter()
            .position(|entry| entry.0 == token)
        {
            let entry = self.pending_content.remove(index).expect("matched token");
            let admission = entry.2.as_ref().and_then(|claim| claim.admission.clone());
            drop(entry);
            if self.last_write_token == Some(token)
                && matches!(
                    *self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
                    EventDeliveryPolicy::ReliablePrepared(_, _)
                        | EventDeliveryPolicy::ReliableCompletion(_, _)
                )
            {
                self.last_source = None;
            }
            if let Some(admission) = admission {
                admission.notify_output_capacity();
            }
        }
    }

    fn detach_content(&mut self, event: &SessionEvent, inline: Option<Option<Inflight>>) {
        let _delivery = self
            .shared
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let inflight = inline.unwrap_or_else(|| {
            self.shared
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take_plain()
        });
        let Some(inflight) = inflight else {
            self.release_tool_output(event);
            // This dequeue has no delivery lease. Earlier pending writes still
            // own their own tokens/source; do not attach either to this event.
            self.last_write_token = None;
            self.last_source = None;
            return;
        };
        let token = EventWriteToken(NEXT_EVENT_WRITE_TOKEN.fetch_add(1, Ordering::Relaxed));
        self.last_write_token = Some(token);
        let mut outbox = self
            .shared
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.last_source = inflight.source.clone();
        outbox.items = outbox.items.saturating_sub(1);
        outbox.bytes = outbox.bytes.saturating_sub(inflight.outbox_bytes);
        self.pending_content.push_back((
            token,
            inflight.reservations,
            inflight.processing,
            inflight.source,
        ));
    }

    fn release_tool_output(&self, event: &SessionEvent) {
        let cost = tool_output_cost(event);
        if cost > 0 {
            self.pending_tool_output_cost
                .fetch_sub(cost, Ordering::AcqRel);
        }
    }
}

/// Only call for an event which the child supervisor never forwarded.
pub(crate) fn discard_unforwarded_terminal(event: &SessionEvent) {
    let mut leaf = event;
    while let SessionEvent::SubagentTranscript { event, .. } = leaf {
        leaf = event;
    }
    if let SessionEvent::ToolTerminalAvailable { written, .. } = leaf {
        written.confirm(tools::TerminalPresentationStatus::Discarded);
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
        while let Ok(queued) = self.rx.try_recv() {
            let (event, _, inline) = queued.into_parts();
            if self.discard_unforwarded_child_terminals {
                discard_unforwarded_terminal(&event);
            }
            let lease = inline.unwrap_or_else(|| {
                self.shared
                    .inflight
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take_plain()
            });
            if lease.is_none() {
                self.release_tool_output(&event);
            }
            drop(lease);
        }
        let mut inflight = self
            .shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        inflight.entries.clear();
        inflight.trailing_native = 0;
        drop(inflight);
        let mut outbox = self
            .shared
            .outbox
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        outbox.items = 0;
        outbox.bytes = 0;
        drop(outbox);
        self.pending_content.clear();
        self.last_source = None;
        self.shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .presentation_source = None;
        // A dead receiver no longer needs the estimator or its retained index.
        // Outstanding prepared/source claims keep their own actual owners.
        self.shared.receiver_dropped.store(true, Ordering::Release);
        self.shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let mut policy = self.shared.policy.lock().unwrap_or_else(|e| e.into_inner());
        if let EventDeliveryPolicy::ReliablePrepared(budget, _)
        | EventDeliveryPolicy::ReliableCompletion(budget, _) = &*policy
        {
            *policy = EventDeliveryPolicy::Reliable(budget.clone());
        }
    }
}

fn event_is_control(event: &SessionEvent) -> bool {
    match event {
        // A transcript is content when the inner event is content. Terminal
        // wrappers keep the reserved quota.
        SessionEvent::SubagentTranscript { event, .. } => event_is_control(event),
        SessionEvent::ForkBarrier { .. }
        | SessionEvent::OutputBarrier { .. }
        | SessionEvent::HistoryPosition { .. }
        | SessionEvent::Stopped { .. }
        | SessionEvent::TurnEnded { .. }
        | SessionEvent::PromptCompletedBeforeStart { .. }
        | SessionEvent::Error { .. }
        | SessionEvent::StreamStarted
        | SessionEvent::ReasoningStarted
        | SessionEvent::ReasoningFinished { .. }
        | SessionEvent::Retrying { .. }
        | SessionEvent::RetryAttemptStarted { .. }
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
        | SessionEvent::CommandsChanged { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::SkillInvocationUpdated { .. }
        | SessionEvent::ExtensionOperationUpdated { .. }
        | SessionEvent::McpServersUpdated { .. }
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::ToolPhaseChanged { .. }
        | SessionEvent::InteractionOpened { .. }
        | SessionEvent::InteractionClosed { .. }
        | SessionEvent::SubagentStatusChanged { .. }
        | SessionEvent::EffectivePermissionModeChanged { .. } => true,
        // Prompt text, queue bodies, task notifications, and subagent status carry payload.
        // They are not exempted by labeling them control events.
        SessionEvent::TextDelta { .. }
        | SessionEvent::ReasoningDelta { .. }
        | SessionEvent::ToolCallWriting { .. }
        | SessionEvent::ToolCallPrepared { .. }
        | SessionEvent::ToolCallReconciled { .. }
        | SessionEvent::ToolStarted { .. }
        | SessionEvent::ToolTerminalAvailable { .. }
        | SessionEvent::ToolFinished { .. }
        | SessionEvent::TodosUpdated { .. }
        | SessionEvent::ToolOutputDelta { .. }
        | SessionEvent::ToolOutputBytes { .. }
        | SessionEvent::PromptQueueState { .. }
        | SessionEvent::PromptStarted { .. }
        | SessionEvent::PromptSteered { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::CompactionSummary { .. }
        | SessionEvent::SubagentUpdated { .. }
        | SessionEvent::AgentMessageReceived { .. }
        | SessionEvent::TaskStarted { .. }
        | SessionEvent::TaskCompleted { .. }
        | SessionEvent::BackgroundWakeStarted { .. } => false,
    }
}

// Heap owned by the queued event. Capacity matters here: these values are moved,
// not serialized or cloned. ConfigCommitted carries its precommit superset guard.
pub(crate) fn event_payload_bytes(event: &SessionEvent) -> usize {
    fn strings<'a>(values: impl IntoIterator<Item = &'a String>) -> usize {
        values
            .into_iter()
            .fold(0usize, |n, s| n.saturating_add(s.capacity()))
    }
    fn optional(s: &Option<String>) -> usize {
        s.as_ref().map_or(0, String::capacity)
    }
    fn source(s: &DisplaySource) -> usize {
        s.owner
            .session_id
            .capacity()
            .saturating_add(optional(&s.owner.executor_id))
            .saturating_add(optional(&s.owner.turn_id))
    }
    let heap = match event {
        SessionEvent::CommandsChanged { commands } => commands.iter().fold(
            commands
                .capacity()
                .saturating_mul(std::mem::size_of::<crate::slash_commands::AvailableCommand>()),
            |n, command| n.saturating_add(command.allocation_bytes()),
        ),
        SessionEvent::TextDelta { text }
        | SessionEvent::ReasoningDelta { text }
        | SessionEvent::Notice { text }
        | SessionEvent::Error { message: text } => text.capacity(),
        SessionEvent::ToolCallWriting { name, .. } => optional(name),
        SessionEvent::ToolCallPrepared {
            call_id,
            name,
            summary,
            display,
        }
        | SessionEvent::ToolStarted {
            call_id,
            name,
            summary,
            display,
        } => strings([call_id, name, summary])
            .saturating_add(display.as_ref().map_or(0, display_heap_bytes)),
        SessionEvent::ToolCallReconciled {
            call_id,
            provider_call_id,
        } => strings([call_id, provider_call_id]),
        SessionEvent::ToolFinished {
            call_id,
            name,
            summary,
            preview,
            display,
            ..
        } => strings([call_id, name, summary, preview])
            .saturating_add(display.as_ref().map_or(0, display_heap_bytes)),
        SessionEvent::ToolTerminalAvailable {
            call_id,
            terminal_id,
            ..
        } => strings([call_id, terminal_id]),
        SessionEvent::ToolOutputDelta {
            call_id,
            name,
            text,
        } => strings([call_id, name, text]),
        SessionEvent::ToolOutputBytes {
            call_id,
            name,
            text,
            bytes,
        } => strings([call_id, name, text]).saturating_add(bytes.capacity()),
        SessionEvent::ToolPhaseChanged { call_id, .. } => call_id.capacity(),
        SessionEvent::PromptStarted {
            prompt_id,
            text,
            skill_name,
        } => strings([prompt_id, text]).saturating_add(optional(skill_name)),
        SessionEvent::PromptSteered { prompt_id, text } => strings([prompt_id, text]),
        SessionEvent::PromptQueued { prompt_id, preview } => strings([prompt_id, preview]),
        SessionEvent::PromptQueueState {
            running_prompt_id,
            running_key,
            queued,
        } => queued.iter().fold(
            optional(running_prompt_id)
                .saturating_add(
                    running_key
                        .as_ref()
                        .map_or(0, |key| key.prompt_id.capacity()),
                )
                .saturating_add(
                    queued
                        .capacity()
                        .saturating_mul(std::mem::size_of::<QueuedPromptView>()),
                ),
            |n, row| {
                row.image_spans.iter().fold(
                    n.saturating_add(strings([&row.prompt_id, &row.text, &row.preview]))
                        .saturating_add(
                            row.image_spans
                                .capacity()
                                .saturating_mul(std::mem::size_of::<ImageSpan>()),
                        ),
                    |n, image| {
                        n.saturating_add(strings([&image.id, &image.placeholder]))
                            .saturating_add(match &image.image {
                                protocol::ImageRef::Path { path } => path.capacity(),
                                protocol::ImageRef::Url { url } => url.capacity(),
                            })
                    },
                )
            },
        ),
        SessionEvent::TurnEnded {
            prompt_id, outcome, ..
        }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => prompt_id
            .capacity()
            .saturating_add(match outcome {
                TurnOutcome::Completed { final_text } => final_text.capacity(),
                TurnOutcome::Error { message }
                | TurnOutcome::RejectedInteraction { message, .. } => message.capacity(),
                TurnOutcome::WaitingUser {
                    question_id,
                    message,
                } => strings([question_id, message]),
                TurnOutcome::Steered { target_prompt_id } => target_prompt_id.capacity(),
                TurnOutcome::Cancelled
                | TurnOutcome::PermissionDenied
                | TurnOutcome::Empty
                | TurnOutcome::StationarityEnded
                | TurnOutcome::MaxTurnsReached { .. } => 0,
            })
            .saturating_add(match event {
                SessionEvent::TurnEnded {
                    report: Some(r), ..
                } => r.heap_bytes(false),
                _ => 0,
            }),
        SessionEvent::TodosUpdated {
            items, prompt_text, ..
        } => items.iter().fold(
            prompt_text.capacity().saturating_add(
                items
                    .capacity()
                    .saturating_mul(std::mem::size_of::<tools::TodoItem>()),
            ),
            |n, item| n.saturating_add(strings([&item.id, &item.content])),
        ),
        SessionEvent::SkillInvocationUpdated {
            prompt_id,
            display,
            error,
            ..
        } => prompt_id
            .capacity()
            .saturating_add(optional(error))
            .saturating_add(display.as_ref().map_or(0, |d| {
                strings([
                    &d.name,
                    &d.source,
                    &d.base_directory,
                    &d.original_input,
                    &d.args_preview,
                    &d.body_preview,
                ])
            })),
        SessionEvent::ExtensionOperationUpdated {
            operation_id,
            error,
            ..
        } => operation_id.capacity().saturating_add(optional(error)),
        SessionEvent::McpServersUpdated {
            operation_id,
            servers,
            ..
        } => servers.iter().fold(
            operation_id.capacity().saturating_add(
                servers
                    .capacity()
                    .saturating_mul(std::mem::size_of::<mcp::McpServerInfo>()),
            ),
            |n, server| {
                n.saturating_add(server.name.capacity())
                    .saturating_add(optional(&server.last_error))
            },
        ),
        SessionEvent::DisplayStarted {
            id, source: owner, ..
        }
        | SessionEvent::CompactionStarted {
            id, source: owner, ..
        } => id.capacity().saturating_add(source(owner)),
        SessionEvent::CompactionSummary { id, text, .. } => strings([id, text]),
        SessionEvent::CompactionFinished { id, error, .. } => {
            id.capacity().saturating_add(optional(error))
        }
        SessionEvent::CommandTerminal { id, name, .. } => strings([id, name]),
        SessionEvent::InteractionOpened { key } | SessionEvent::InteractionClosed { key } => {
            key.capacity()
        }
        SessionEvent::AgentMessageReceived {
            message_id,
            sender_path,
            body,
            background_tasks,
            ..
        } => strings([message_id, sender_path, body])
            .saturating_add(background_tasks.as_ref().map_or(0, |r| r.heap_bytes(false))),
        SessionEvent::SubagentUpdated { snapshot: d } => [
            &d.root_session_id,
            &d.session_id,
            &d.parent_session_id,
            &d.canonical_path,
            &d.task_name,
            &d.role_name,
        ]
        .into_iter()
        .fold(0usize, |n, s| n.saturating_add(s.capacity()))
        .saturating_add(
            [
                &d.last_turn_id,
                &d.message,
                &d.session_path,
                &d.reload_failure,
                &d.task_line,
                &d.activity_name,
                &d.activity_summary,
                &d.segment_started_at,
            ]
            .into_iter()
            .fold(0usize, |n, s| n.saturating_add(optional(s))),
        ),
        SessionEvent::SubagentStatusChanged { patch: d } => d
            .agent_id
            .capacity()
            .saturating_add(optional(&d.submission_id))
            .saturating_add(optional(&d.message)),
        SessionEvent::SubagentTranscript {
            agent_id,
            source: owner,
            correlation,
            event,
            ..
        } => agent_id
            .capacity()
            .saturating_add(correlation.root_session_id.capacity())
            .saturating_add(optional(&correlation.parent_session_id))
            .saturating_add(correlation.session_id.capacity())
            .saturating_add(correlation.agent_path.capacity())
            .saturating_add(optional(&correlation.turn_id))
            .saturating_add(optional(&correlation.tool_call_id))
            .saturating_add(owner.as_ref().map_or(0, source))
            .saturating_add(event_payload_bytes(event)),
        SessionEvent::TaskStarted {
            session_id,
            task_id,
            tool_call_id,
            command,
            description,
            cwd,
            ..
        } => strings([session_id, task_id, command])
            .saturating_add(optional(tool_call_id))
            .saturating_add(optional(description))
            .saturating_add(optional(cwd)),
        SessionEvent::TaskCompleted {
            session_id,
            task_id,
            tool_call_id,
            label,
            summary,
            ..
        } => strings([session_id, task_id, label, summary]).saturating_add(optional(tool_call_id)),
        SessionEvent::BackgroundWakeStarted { turn_id, task_ids } => task_ids
            .iter()
            .fold(turn_id.capacity(), |n, id| n.saturating_add(id.capacity())),
        // These have no content output; their operation/lifecycle owner already
        // exists. They must remain deliverable under content pressure.
        SessionEvent::ConfigCommitted { .. }
        | SessionEvent::Stopped { .. }
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::ForkBarrier { .. }
        | SessionEvent::OutputBarrier { .. }
        | SessionEvent::HistoryPosition { .. }
        | SessionEvent::StreamStarted
        | SessionEvent::ReasoningStarted
        | SessionEvent::ReasoningFinished { .. }
        | SessionEvent::Retrying { .. }
        | SessionEvent::RetryAttemptStarted { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ModelWindows { .. }
        | SessionEvent::OperationStarted { .. }
        | SessionEvent::OperationFinished { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::EffectivePermissionModeChanged { .. } => return 0,
    };
    std::mem::size_of::<SessionEvent>().saturating_add(heap)
}

fn display_heap_bytes(display: &ToolDisplayData) -> usize {
    fn strings<'a>(values: impl IntoIterator<Item = &'a String>) -> usize {
        values
            .into_iter()
            .fold(0usize, |n, s| n.saturating_add(s.capacity()))
    }
    fn vector<T>(v: &Vec<T>) -> usize {
        v.capacity().saturating_mul(std::mem::size_of::<T>())
    }
    match display {
        ToolDisplayData::Execute(d) => d
            .command
            .capacity()
            .saturating_add(d.task_id.as_ref().map_or(0, String::capacity))
            .saturating_add(d.terminal_id.as_ref().map_or(0, String::capacity)),
        ToolDisplayData::Edit(d) => d.hunks.iter().fold(
            d.path
                .capacity()
                .saturating_add(d.preview.as_ref().map_or(0, String::capacity))
                .saturating_add(vector(&d.hunks)),
            |n, h| {
                h.lines.iter().fold(
                    n.saturating_add(h.header.capacity())
                        .saturating_add(vector(&h.lines)),
                    |n, l| n.saturating_add(l.text.capacity()),
                )
            },
        ),
        ToolDisplayData::Read(d) => strings([&d.path, &d.content]),
        ToolDisplayData::Search(d) => d.groups.iter().fold(
            strings([&d.pattern, &d.scope]).saturating_add(vector(&d.groups)),
            |n, g| {
                g.lines.iter().fold(
                    n.saturating_add(g.path.capacity())
                        .saturating_add(vector(&g.lines)),
                    |n, l| {
                        n.saturating_add(l.text.capacity())
                            .saturating_add(vector(&l.matched_ranges))
                    },
                )
            },
        ),
        ToolDisplayData::List(d) => d.rows.iter().fold(
            d.root.capacity().saturating_add(vector(&d.rows)),
            |n, row| {
                n.saturating_add(match row {
                    tools::ListRow::File { path, .. } | tools::ListRow::Directory { path, .. } => {
                        path.capacity()
                    }
                    tools::ListRow::Summary { text, .. } | tools::ListRow::Notice { text } => {
                        text.capacity()
                    }
                })
            },
        ),
        ToolDisplayData::Task(d) => d.tasks.iter().fold(vector(&d.tasks), |n, t| {
            n.saturating_add(strings([&t.id, &t.output]))
        }),
        ToolDisplayData::Mcp(d) => {
            strings([&d.server, &d.tool, &d.arguments_preview, &d.result_preview])
        }
        ToolDisplayData::Skill(d) => strings([
            &d.name,
            &d.source,
            &d.base_directory,
            &d.args_preview,
            &d.body_preview,
        ]),
        ToolDisplayData::PermissionDetails(text) => text.capacity(),
    }
}

fn legacy_event_payload_bytes(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::CommandsChanged { .. } | SessionEvent::ToolCallReconciled { .. } => {
            event_payload_bytes(event)
        }
        SessionEvent::TurnEnded {
            prompt_id, outcome, ..
        }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => prompt_id
            .len()
            .saturating_add(match outcome {
                TurnOutcome::Completed { final_text } => final_text.len(),
                TurnOutcome::Error { message }
                | TurnOutcome::RejectedInteraction { message, .. } => message.len(),
                TurnOutcome::WaitingUser {
                    question_id,
                    message,
                } => question_id.len().saturating_add(message.len()),
                _ => 0,
            })
            .saturating_add(match event {
                SessionEvent::TurnEnded {
                    report: Some(r), ..
                } => r.heap_bytes(true),
                _ => 0,
            }),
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
        SessionEvent::ToolOutputBytes { text, bytes, .. } => text.len().saturating_add(bytes.len()),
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
        SessionEvent::ToolTerminalAvailable {
            call_id,
            terminal_id,
            ..
        } => call_id.len() + terminal_id.len(),
        SessionEvent::CommandTerminal { name, .. } => name.len(),
        SessionEvent::DisplayStarted { id, .. } | SessionEvent::CompactionStarted { id, .. } => {
            id.len()
        }
        SessionEvent::CompactionFinished { id, error, .. } => {
            id.len() + error.as_ref().map(String::len).unwrap_or(0)
        }
        SessionEvent::SubagentStatusChanged { patch } => patch.allocation_bytes(),
        SessionEvent::AgentMessageReceived {
            message_id,
            sender_path,
            body,
            background_tasks,
            ..
        } => (message_id.len() + sender_path.len() + body.len())
            .saturating_add(background_tasks.as_ref().map_or(0, |r| r.heap_bytes(true))),
        SessionEvent::SubagentUpdated { snapshot } => subagent_snapshot_bytes(snapshot),
        SessionEvent::SubagentTranscript { event, .. } => legacy_event_payload_bytes(event),
        SessionEvent::TaskStarted {
            session_id,
            task_id,
            tool_call_id,
            command,
            description,
            cwd,
            ..
        } => {
            session_id.len()
                + task_id.len()
                + tool_call_id.as_ref().map(String::len).unwrap_or(0)
                + command.len()
                + description.as_ref().map(String::len).unwrap_or(0)
                + cwd.as_ref().map(String::len).unwrap_or(0)
        }
        SessionEvent::TaskCompleted {
            session_id,
            task_id,
            tool_call_id,
            label,
            summary,
            ..
        } => {
            session_id.len()
                + task_id.len()
                + tool_call_id.as_ref().map(String::len).unwrap_or(0)
                + label.len()
                + summary.len()
        }
        SessionEvent::BackgroundWakeStarted { turn_id, task_ids } => {
            turn_id.len() + task_ids.iter().map(String::len).sum::<usize>()
        }
        SessionEvent::StreamStarted
        | SessionEvent::ReasoningStarted
        | SessionEvent::ReasoningFinished { .. }
        | SessionEvent::Retrying { .. }
        | SessionEvent::RetryAttemptStarted { .. }
        | SessionEvent::ToolPhaseChanged { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ConfigCommitted { .. }
        | SessionEvent::ModelWindows { .. }
        | SessionEvent::OperationStarted { .. }
        | SessionEvent::OperationFinished { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::ForkBarrier { .. }
        | SessionEvent::OutputBarrier { .. }
        | SessionEvent::HistoryPosition { .. }
        | SessionEvent::Stopped { .. }
        | SessionEvent::InteractionOpened { .. }
        | SessionEvent::InteractionClosed { .. }
        | SessionEvent::EffectivePermissionModeChanged { .. } => 0,
    }
}

fn skill_display_bytes(display: &SkillInvocationDisplay) -> usize {
    display.name.len()
        + display.original_input.len()
        + display.args_preview.len()
        + display.body_preview.len()
}

fn subagent_snapshot_bytes(snapshot: &AgentSnapshot) -> usize {
    snapshot.projection_bytes(false)
}

fn tool_output_cost(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::ToolOutputDelta { text, .. } => {
            text.len().saturating_add(TOOL_OUTPUT_EVENT_OVERHEAD)
        }
        SessionEvent::ToolOutputBytes { text, bytes, .. } => text
            .len()
            .saturating_add(bytes.len())
            .saturating_add(TOOL_OUTPUT_EVENT_OVERHEAD),
        _ => 0,
    }
}

#[derive(Debug)]
pub enum SubscribeError {
    AlreadySubscribed,
}

#[cfg(test)]
mod tests {
    #[test]
    fn bg_contract_report_wire_event_bytes() {
        use super::*;
        let event = SessionEvent::AgentMessageReceived {
            message_id: String::new(),
            sender_path: String::new(),
            body: String::new(),
            truncated: false,
            is_result: true,
            background_tasks: Some(serde_json::from_value(serde_json::json!({
                "owner_agent_path":"/root/agent",
                "detached_running":[{"task_id":"b-41","status":"running","command_summary":"npm run dev"}]
            })).unwrap()),
        };
        let minimum = std::mem::size_of::<protocol::BackgroundTaskReportEntry>()
            + "/root/agentb-41npm run dev".len();
        assert!(event_payload_bytes(&event) >= minimum);
        assert_eq!(legacy_event_payload_bytes(&event), minimum);
    }

    #[test]
    fn usage_event_preserves_cache_visibility_flags_and_unknown_used() {
        use super::*;

        let ledger = chat::TokenLedger {
            last_input_tokens: Some(10),
            total_input_tokens: 10,
            total_cached_input_tokens: 4,
            cache_counts_incomplete: true,
            reported_zero: false,
            ..Default::default()
        };
        let cache = CacheUsageSnapshot::from(&ledger);
        assert!(cache.cache_counts_incomplete);
        let event = cache.event_for_display(None);
        assert_eq!(event.usage(), None);
        assert_eq!(event.cache_usage(), Some(cache));

        let zero = CacheUsageSnapshot {
            reported_zero: true,
            ..Default::default()
        };
        assert_eq!(zero.event(0).usage(), Some((0, zero)));
    }

    #[test]
    fn stale_scoped_tool_identity_cannot_change_the_new_turn() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let (sender, _receiver) = session_event_channel();
        let sender =
            sender.with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(64, 65536)));
        sender.bind_identity("session", "executor", &session, 0);
        assert!(sender.set_turn_generation("old", 1));
        let old = sender.scoped_turn("old", 1);
        assert!(sender.set_turn_generation("new", 2));
        let new = sender.scoped_turn("new", 2);
        let identity_path = super::super::event_identity::identity_path(&session);
        assert!(!identity_path.exists());
        assert!(old.alloc_tool_display_id("stale-call").is_err());
        assert!(!identity_path.exists());
        let id = new.alloc_tool_display_id("new-call").unwrap();
        assert_eq!(id, "tool:session:executor:new:0");
        let persisted = std::fs::read_to_string(identity_path).unwrap();
        assert!(!persisted.contains("stale-call"));
        assert!(persisted.contains("new-call"));
    }

    #[test]
    fn same_turn_epoch_advance_allows_subsequent_tool_batch_and_finalize_while_stale_fails() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let (sender, _receiver) = session_event_channel();
        let sender =
            sender.with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(64, 65536)));
        sender.bind_identity("session", "executor", &session, 0);
        assert!(sender.set_turn_generation("turn-1", 1));
        let scoped = sender.scoped_turn("turn-1", 1);

        // Capture a pre-compaction DisplayAllocation carrying history_epoch == 0.
        let before_compaction = scoped.display_id(DisplayKind::Assistant).unwrap();
        assert_eq!(before_compaction.source.history_epoch, 0);

        // Advance history_epoch within the same turn (simulating hard compaction).
        sender.set_history_epoch(1);

        let batch_req = scoped
            .tool_batch_request(chat::ToolBatchMode::Normal)
            .unwrap()
            .expect("reliable policy produces tool batch request");
        assert_eq!(batch_req.turn_id, "turn-1");
        assert!(before_compaction
            .sender
            .tool_batch_request(chat::ToolBatchMode::Normal)
            .unwrap()
            .is_some());

        let reserved_1 = "tool:v4:0123456789abcdef0123456789abcdef:8:executor:0:1";
        let reserved_2 = "tool:v4:0123456789abcdef0123456789abcdef:8:executor:0:2";
        let batch_id = "b:0123456789abcdef0123456789abcdef:1";

        assert_eq!(
            scoped
                .finalize_reserved_tool_display_id(reserved_1, "call-1", batch_id, 0)
                .unwrap(),
            reserved_1
        );
        assert_eq!(
            before_compaction
                .sender
                .finalize_reserved_tool_display_id(reserved_2, "call-2", batch_id, 1)
                .unwrap(),
            reserved_2
        );

        let projection_contents = std::fs::read_to_string(chat::projection_path(&session)).unwrap();
        let rows: Vec<serde_json::Value> = projection_contents
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert!(
            rows.iter().any(|row| {
                row.get("type").and_then(serde_json::Value::as_str) == Some("reserve")
                    && row.get("id").and_then(serde_json::Value::as_str) == Some(reserved_1)
                    && row
                        .pointer("/source/history_epoch")
                        .and_then(serde_json::Value::as_u64)
                        == Some(1)
            }),
            "expected Reserve row for {reserved_1} with history_epoch=1 in {projection_contents}"
        );
        assert!(
            rows.iter().any(|row| {
                row.pointer("/payload/nativeProjection/displayId")
                    .and_then(serde_json::Value::as_str)
                    == Some(reserved_1)
                    && row
                        .pointer("/source/history_epoch")
                        .and_then(serde_json::Value::as_u64)
                        == Some(1)
            }),
            "expected nativeProjection row for {reserved_1} with history_epoch=1 in {projection_contents}"
        );
        assert!(
            rows.iter().any(|row| {
                row.pointer("/payload/nativeProjection/displayId")
                    .and_then(serde_json::Value::as_str)
                    == Some(reserved_2)
                    && row
                        .pointer("/source/history_epoch")
                        .and_then(serde_json::Value::as_u64)
                        == Some(1)
            }),
            "expected nativeProjection row for {reserved_2} with history_epoch=1 in {projection_contents}"
        );

        // Stale case 1: source carries a higher history_epoch than identity (e.g. rewind/rollback).
        sender.set_history_epoch(2);
        let future_epoch = sender.scoped_turn("turn-1", 1);
        sender.set_history_epoch(1);
        assert!(future_epoch
            .tool_batch_request(chat::ToolBatchMode::Normal)
            .is_err());
        assert!(future_epoch
            .finalize_reserved_tool_display_id(
                "tool:v4:0123456789abcdef0123456789abcdef:8:executor:0:3",
                "call-future",
                batch_id,
                2,
            )
            .is_err());

        // Stale case 2: turn/generation advanced past scoped handle.
        let old = sender.scoped_turn("turn-1", 1);
        assert!(sender.set_turn_generation("turn-2", 2));
        assert!(old.tool_batch_request(chat::ToolBatchMode::Normal).is_err());
        assert!(old
            .finalize_reserved_tool_display_id(
                "tool:v4:0123456789abcdef0123456789abcdef:8:executor:0:4",
                "call-old",
                batch_id,
                3,
            )
            .is_err());
    }

    #[test]
    fn route_refresh_pair_admits_exact_values_and_preserves_individual_tokens() {
        use super::*;

        let budget = ContentBudget::new(100, 32768);
        let reject_exact_usage = Arc::new(AtomicBool::new(true));
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), {
            let reject_exact_usage = reject_exact_usage.clone();
            move |event, _| super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: if matches!(
                    event,
                    SessionEvent::Usage {
                        used_tokens: 12,
                        ..
                    }
                ) && reject_exact_usage.load(Ordering::Acquire)
                {
                    65536
                } else {
                    128
                },
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let baseline = budget.snapshot();
        let reservation = sender.reserve_route_outbox().unwrap().unwrap();
        let sample_windows = sampler::ModelWindows {
            context_window: 100,
            context_window_known: true,
            max_completion_tokens: 20,
        };
        assert!(sender
            .prepare_route_refresh(sample_windows, Some(12), Default::default(), reservation)
            .is_err());
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
        assert_eq!(admission.pending_claims_for_test(), 0);
        assert_eq!(budget.snapshot(), baseline);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        reject_exact_usage.store(false, Ordering::Release);
        let reservation = sender.reserve_route_outbox().unwrap().unwrap();
        let refresh = sender
            .prepare_route_refresh(sample_windows, Some(12), Default::default(), reservation)
            .unwrap();
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 2);
        refresh.publish().unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::ModelWindows {
                context_window: 100,
                context_window_known: true,
                max_completion_tokens: 20,
            })
        ));
        assert_eq!(receiver.last_usage_origin(), Some(RouteUsageOrigin::Window));
        let window_token = receiver.last_write_token().expect("route window token");
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage {
                used_tokens: 12,
                ..
            })
        ));
        assert_eq!(
            receiver.last_usage_origin(),
            Some(RouteUsageOrigin::Usage {
                context_window: 100
            })
        );
        let usage_token = receiver.last_write_token().expect("route usage token");
        assert_ne!(usage_token, window_token);
        assert!(receiver.processing_workspace(Some(window_token)).is_some());
        assert!(receiver.processing_workspace(Some(usage_token)).is_some());
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
        receiver.finish_write_token(usage_token);
        assert!(receiver.processing_workspace(Some(window_token)).is_some());
        receiver.finish_write_token(window_token);
        assert_eq!(admission.pending_claims_for_test(), 0);
        assert_eq!(budget.snapshot(), baseline);

        for known in [false, true, false] {
            let windows = sampler::ModelWindows {
                context_window: 256000,
                context_window_known: known,
                max_completion_tokens: 4096,
            };
            let reservation = sender.reserve_route_outbox().unwrap().unwrap();
            let refresh = sender
                .prepare_route_refresh(windows, Some(12), Default::default(), reservation)
                .unwrap();
            refresh.publish().unwrap();
            assert!(matches!(
                receiver.try_recv(),
                Ok(SessionEvent::ModelWindows {
                    context_window: 256000,
                    context_window_known,
                    max_completion_tokens: 4096,
                }) if context_window_known == known
            ));
            assert_eq!(receiver.last_usage_origin(), Some(RouteUsageOrigin::Window));
            let window_token = receiver.last_write_token().expect("route window token");
            assert!(matches!(
                receiver.try_recv(),
                Ok(SessionEvent::Usage {
                    used_tokens: 12,
                    ..
                })
            ));
            assert_eq!(
                receiver.last_usage_origin(),
                Some(RouteUsageOrigin::Usage {
                    context_window: 256000
                })
            );
            let usage_token = receiver.last_write_token().expect("route usage token");
            assert_ne!(usage_token, window_token);
            receiver.finish_write_token(usage_token);
            receiver.finish_write_token(window_token);
            assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
            assert_eq!(admission.pending_claims_for_test(), 0);
            assert_eq!(budget.snapshot(), baseline);
        }
    }

    #[test]
    fn route_window_channel_preserves_known_flag_flips_on_same_compatibility_limit() {
        use super::*;

        let (sender, mut receiver) = session_event_channel();
        for known in [false, true, false] {
            let windows = sampler::ModelWindows {
                context_window: 256000,
                context_window_known: known,
                max_completion_tokens: 4096,
            };
            sender
                .send_route_window(SessionEvent::ModelWindows {
                    context_window: windows.context_window,
                    context_window_known: known,
                    max_completion_tokens: windows.max_completion_tokens,
                })
                .unwrap();
            assert!(matches!(
                receiver.try_recv(),
                Ok(SessionEvent::ModelWindows {
                    context_window_known,
                    ..
                }) if context_window_known == known
            ));
        }
    }

    #[test]
    fn route_refresh_pair_rolls_back_after_policy_switch_or_receiver_close() {
        use super::*;

        for close in [false, true] {
            let budget = ContentBudget::new(100, 32768);
            let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
                super::super::EventProcessingEstimate {
                    workspace_items: 0,
                    workspace_bytes: 128,
                    retained_growth: 0,
                }
            })
            .unwrap();
            let (sender, receiver) = session_event_channel();
            let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.clone(),
            ));
            let baseline = budget.snapshot();
            let reservation = sender.reserve_route_outbox().unwrap().unwrap();
            let refresh = sender
                .prepare_route_refresh(
                    sampler::ModelWindows {
                        context_window: 100,
                        context_window_known: true,
                        max_completion_tokens: 20,
                    },
                    Some(12),
                    Default::default(),
                    reservation,
                )
                .unwrap();
            let receiver = if close {
                drop(receiver);
                None
            } else {
                sender.clone().with_policy(EventDeliveryPolicy::Native);
                Some(receiver)
            };
            assert!(refresh.publish().is_err());
            assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
            assert_eq!(admission.pending_claims_for_test(), 0);
            assert_eq!(budget.snapshot(), baseline);
            if let Some(mut receiver) = receiver {
                assert!(matches!(
                    receiver.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
            }
        }
    }

    #[test]
    fn local_completion_receiver_drop_retires_indexed_and_prepared_slots() {
        use super::*;
        let (done, completed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let budget = ContentBudget::new(32, 4 * 1024 * 1024);
            let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
                super::super::EventProcessingEstimate {
                    workspace_items: 0,
                    workspace_bytes: 0,
                    retained_growth: 0,
                }
            })
            .unwrap();
            let (sender, receiver) = session_event_channel();
            let sender =
                sender.with_policy(EventDeliveryPolicy::ReliablePrepared(budget, admission));
            let rejected = sender.prepare_local_completion("rejected").unwrap();
            assert_eq!(sender.shared.outbox.lock().unwrap().items, 1);
            drop(rejected);
            assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
            sender.prepare_local_completion("indexed").unwrap().commit();
            sender
                .prepare_local_completion("prepared")
                .unwrap()
                .commit();
            assert!(sender.set_turn_generation("prepared", 1));
            let stale = sender.scoped_turn("prepared", 2);
            assert!(stale
                .send_local_turn_ended("prepared", true, false)
                .is_err());
            assert_eq!(sender.shared.outbox.lock().unwrap().items, 2);

            let mut failure = None;
            let terminal = sender
                .prepare_event(
                    SessionEvent::TurnEnded {
                        report: None,
                        prompt_id: "prepared".into(),
                        outcome: TurnOutcome::Empty,
                    },
                    &mut failure,
                )
                .unwrap();
            assert_eq!(sender.shared.outbox.lock().unwrap().items, 2);
            drop(receiver);
            assert!(matches!(
                terminal.send(&mut failure),
                Err(SessionSendFailure::Closed)
            ));
            assert!(sender.shared.completions.lock().unwrap().is_none());
            let outbox = sender.shared.outbox.lock().unwrap();
            assert_eq!((outbox.items, outbox.bytes), (0, 0));
            done.send(()).unwrap();
        });
        completed
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("local completion receiver drop did not retire reservations");
    }

    #[test]
    fn mixed_policy_dequeue_before_delivery_lock_keeps_packet_ownership() {
        use super::*;
        let (sender, mut receiver) = session_event_channel();
        sender
            .send(crate::CacheUsageSnapshot::default().event(1))
            .unwrap();
        let first = receiver.rx.try_recv().unwrap();
        let reliable = sender
            .clone()
            .with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(8, 8192)));
        reliable
            .send(crate::CacheUsageSnapshot::default().event(2))
            .unwrap();
        let (event, _, inline) = first.into_parts();
        receiver.detach_content(&event, inline);
        assert!(receiver.last_write_token().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 2, .. })
        ));
        assert!(receiver.last_write_token().is_some());
        receiver.finish_write();

        reliable
            .send(crate::CacheUsageSnapshot::default().event(3))
            .unwrap();
        let first = receiver.rx.try_recv().unwrap();
        let native = sender.with_policy(EventDeliveryPolicy::Native);
        native
            .send(crate::CacheUsageSnapshot::default().event(4))
            .unwrap();
        let (event, _, inline) = first.into_parts();
        receiver.detach_content(&event, inline);
        assert!(receiver.last_write_token().is_some());
        receiver.finish_write();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 4, .. })
        ));
        assert!(receiver.last_write_token().is_none());
    }

    #[test]
    fn native_delivery_counter_overflow_does_not_enqueue() {
        use super::*;
        let (sender, mut receiver) = session_event_channel();
        sender.shared.inflight.lock().unwrap().trailing_native = usize::MAX;
        assert!(matches!(
            sender.send(crate::CacheUsageSnapshot::default().event(1)),
            Err(SessionSendError::Budget(_))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        sender.shared.inflight.lock().unwrap().trailing_native = 0;
    }

    #[test]
    fn ordinary_mixed_policy_keeps_tokens_sources_and_budget_with_packets() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let (sender, mut receiver) = session_event_channel();
        sender
            .send(crate::CacheUsageSnapshot::default().event(1))
            .unwrap();
        sender
            .send(crate::CacheUsageSnapshot::default().event(2))
            .unwrap();
        let reliable = sender
            .clone()
            .with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
        reliable
            .send(SessionEvent::TextDelta {
                text: "hello".into(),
            })
            .unwrap();
        let native = sender.clone().with_policy(EventDeliveryPolicy::Native);
        native
            .send(crate::CacheUsageSnapshot::default().event(3))
            .unwrap();
        let reliable = sender
            .clone()
            .with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
        reliable
            .send(crate::CacheUsageSnapshot::default().event(4))
            .unwrap();
        let native = sender.clone().with_policy(EventDeliveryPolicy::Native);
        native
            .send(crate::CacheUsageSnapshot::default().event(5))
            .unwrap();
        for expected in [1, 2] {
            assert!(
                matches!(receiver.try_recv(), Ok(SessionEvent::Usage { used_tokens, .. }) if used_tokens == expected)
            );
            assert!(receiver.last_write_token().is_none());
            assert!(receiver.last_source().is_none());
        }
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::TextDelta { .. })
        ));
        let first = receiver.last_write_token().expect("first reliable token");
        assert!(receiver.last_source().is_some());
        assert!(budget.snapshot().bytes > 0);
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 3, .. })
        ));
        assert!(receiver.last_write_token().is_none());
        assert!(receiver.last_source().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 4, .. })
        ));
        let second = receiver.last_write_token().expect("second reliable token");
        assert_ne!(first, second);
        assert!(receiver.last_source().is_some());
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 5, .. })
        ));
        assert!(receiver.last_write_token().is_none());
        receiver.finish_write_token(first);
        receiver.finish_write_token(second);
        drop((receiver, sender, reliable, native));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn ordinary_mixed_policy_receiver_drop_releases_reliable_budget() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let (sender, receiver) = session_event_channel();
        sender
            .send(crate::CacheUsageSnapshot::default().event(1))
            .unwrap();
        let reliable = sender.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
        reliable
            .send(SessionEvent::TextDelta {
                text: "hello".into(),
            })
            .unwrap();
        let native = reliable.clone().with_policy(EventDeliveryPolicy::Native);
        native
            .send(crate::CacheUsageSnapshot::default().event(2))
            .unwrap();
        assert!(budget.snapshot().bytes > 0);
        drop(receiver);
        drop((reliable, native));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn inline_route_events_do_not_shift_ordinary_delivery_leases() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let (sender, mut receiver) = session_event_channel();
        sender
            .send(crate::CacheUsageSnapshot::default().event(1))
            .unwrap();
        let reliable = sender
            .clone()
            .with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
        let mut held = reliable.reserve_route_outbox().unwrap();
        reliable
            .send_route_reserved(
                SessionEvent::ModelWindows {
                    context_window: 100,
                    context_window_known: true,
                    max_completion_tokens: 10,
                },
                Some(RouteUsageOrigin::Window),
                &mut held,
            )
            .unwrap();
        reliable
            .send(SessionEvent::TextDelta {
                text: "held".into(),
            })
            .unwrap();
        let native = reliable.clone().with_policy(EventDeliveryPolicy::Native);
        native
            .send_route_window(SessionEvent::ModelWindows {
                context_window: 200,
                context_window_known: true,
                max_completion_tokens: 10,
            })
            .unwrap();
        native
            .send(crate::CacheUsageSnapshot::default().event(2))
            .unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 1, .. })
        ));
        assert!(receiver.last_write_token().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::ModelWindows {
                context_window: 100,
                ..
            })
        ));
        let route = receiver.last_write_token().expect("reliable route lease");
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::TextDelta { .. })
        ));
        let ordinary = receiver
            .last_write_token()
            .expect("reliable ordinary lease");
        assert_ne!(route, ordinary);
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::ModelWindows {
                context_window: 200,
                ..
            })
        ));
        assert!(receiver.last_write_token().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 2, .. })
        ));
        assert!(receiver.last_write_token().is_none());
        receiver.finish_write_token(route);
        receiver.finish_write_token(ordinary);
        drop((held, receiver, sender, reliable, native));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn route_outbox_policy_change_preserves_packet_ownership() {
        use super::*;
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(8, 8192)));
        let mut held = sender.reserve_route_outbox().unwrap();
        let native = sender.clone().with_policy(EventDeliveryPolicy::Native);
        native
            .send(crate::CacheUsageSnapshot::default().event(1))
            .unwrap();
        sender
            .send_route_reserved(
                SessionEvent::ModelWindows {
                    context_window: 100,
                    context_window_known: true,
                    max_completion_tokens: 10,
                },
                Some(RouteUsageOrigin::Window),
                &mut held,
            )
            .unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 1, .. })
        ));
        assert_eq!(
            receiver.last_write_token(),
            None,
            "native event must not take the route lease"
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::ModelWindows {
                context_window: 100,
                ..
            })
        ));
        assert_eq!(
            receiver.last_write_token(),
            None,
            "route event must use the current Native policy"
        );
        drop(held);
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
    }

    #[test]
    fn route_outbox_native_to_reliable_uses_current_policy() {
        use super::*;
        let (sender, mut receiver) = session_event_channel();
        let mut held = sender.reserve_route_outbox().unwrap();
        assert!(
            held.is_some(),
            "native route must retain its delivery policy across changes"
        );
        let _reliable = sender
            .clone()
            .with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(8, 8192)));
        sender
            .send_route_reserved(
                SessionEvent::ModelWindows {
                    context_window: 100,
                    context_window_known: true,
                    max_completion_tokens: 10,
                },
                Some(RouteUsageOrigin::Window),
                &mut held,
            )
            .unwrap();
        sender
            .send_route_reserved(
                crate::CacheUsageSnapshot::default().event(9),
                Some(RouteUsageOrigin::Usage {
                    context_window: 100,
                }),
                &mut held,
            )
            .unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::ModelWindows {
                context_window: 100,
                ..
            })
        ));
        assert!(receiver.last_write_token().is_some());
        receiver.finish_write();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 9, .. })
        ));
        assert!(receiver.last_write_token().is_some());
        receiver.finish_write();
        drop(held);
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
    }

    #[test]
    fn native_prepared_event_rechecks_policy_when_published() {
        use super::*;
        let (sender, mut receiver) = session_event_channel();
        let mut failure = None;
        let native = sender
            .prepare_event(crate::CacheUsageSnapshot::default().event(1), &mut failure)
            .unwrap();
        let reliable = sender
            .clone()
            .with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(8, 8192)));
        native.send(&mut failure).unwrap();
        let prepared = reliable
            .prepare_event(crate::CacheUsageSnapshot::default().event(2), &mut failure)
            .unwrap();
        let _native = reliable.with_policy(EventDeliveryPolicy::Native);
        prepared.send(&mut failure).unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 1, .. })
        ));
        assert!(receiver.last_write_token().is_some());
        receiver.finish_write();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 2, .. })
        ));
        assert!(receiver.last_write_token().is_some());
        receiver.finish_write();
    }

    #[test]
    fn route_policy_change_to_prepared_admits_actual_processing() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let mut held = sender.reserve_route_outbox().unwrap();
        let prepared = sender
            .clone()
            .with_policy(EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.clone(),
            ));
        sender
            .send_route_reserved(
                crate::CacheUsageSnapshot::default().event(9),
                Some(RouteUsageOrigin::Usage {
                    context_window: 100,
                }),
                &mut held,
            )
            .unwrap();
        assert!(held.is_none());
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 1);
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 9, .. })
        ));
        let token = receiver.last_write_token().expect("prepared route token");
        assert!(receiver.processing_workspace(Some(token)).is_some());
        assert!(budget.snapshot().bytes > 0);
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
        receiver.finish_write_token(token);
        drop((held, receiver, sender, prepared, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn send_keeps_one_policy_when_estimator_changes_shared_policy() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let switch = Arc::new(Mutex::new(None::<SessionEventSender>));
        let from_estimator = switch.clone();
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), move |_, _| {
            if let Some(sender) = from_estimator.lock().unwrap().take() {
                drop(sender.with_policy(EventDeliveryPolicy::Native));
            }
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        sender.bind_identity(
            "synthetic-session",
            "synthetic-executor",
            std::path::Path::new("/tmp"),
            0,
        );
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        *switch.lock().unwrap() = Some(sender.clone());
        sender
            .send(SessionEvent::TextDelta {
                text: "synthetic".into(),
            })
            .unwrap();
        assert!(!sender.is_reliable());
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::TextDelta { .. })
        ));
        let token = receiver.last_write_token().expect("reliable event token");
        assert!(receiver.last_source().is_some());
        assert!(receiver.processing_workspace(Some(token)).is_some());
        assert!(budget.snapshot().bytes > 0);
        receiver.finish_write_token(token);
        drop((receiver, sender, admission, switch));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn route_outbox_reservation_is_atomic_and_drop_returns_slots() {
        use super::*;
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(8, 8192)));
        for _ in 0..(OUTBOX_MAX_ITEMS - 1) {
            sender
                .send(crate::CacheUsageSnapshot::default().event(1))
                .unwrap();
        }
        assert!(sender.reserve_route_outbox().is_err());
        sender
            .send(crate::CacheUsageSnapshot::default().event(2))
            .unwrap();
        assert!(matches!(
            sender.send(crate::CacheUsageSnapshot::default().event(3)),
            Err(SessionSendError::Budget(_))
        ));
        for _ in 0..2 {
            receiver.try_recv().unwrap();
            receiver.finish_write();
        }
        let held = sender.reserve_route_outbox().unwrap();
        assert!(matches!(
            sender.send(crate::CacheUsageSnapshot::default().event(4)),
            Err(SessionSendError::Budget(_))
        ));
        drop(held);
        sender
            .send(crate::CacheUsageSnapshot::default().event(5))
            .unwrap();
        sender
            .send(crate::CacheUsageSnapshot::default().event(6))
            .unwrap();
        assert!(matches!(
            sender.send(crate::CacheUsageSnapshot::default().event(7)),
            Err(SessionSendError::Budget(_))
        ));
    }

    #[test]
    fn route_outbox_reservation_transfers_slots_to_actual_events() {
        use super::*;
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(8, 8192)));
        let mut held = sender.reserve_route_outbox().unwrap();
        sender
            .send_route_reserved(
                SessionEvent::ModelWindows {
                    context_window: 100,
                    context_window_known: true,
                    max_completion_tokens: 10,
                },
                Some(RouteUsageOrigin::Window),
                &mut held,
            )
            .unwrap();
        sender
            .send_route_reserved(
                crate::CacheUsageSnapshot::default().event(9),
                Some(RouteUsageOrigin::Usage {
                    context_window: 100,
                }),
                &mut held,
            )
            .unwrap();
        drop(held);
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::ModelWindows {
                context_window: 100,
                ..
            })
        ));
        assert_eq!(receiver.last_usage_origin(), Some(RouteUsageOrigin::Window));
        receiver.finish_write();
        assert!(matches!(
            receiver.try_recv(),
            Ok(SessionEvent::Usage { used_tokens: 9, .. })
        ));
        assert_eq!(
            receiver.last_usage_origin(),
            Some(RouteUsageOrigin::Usage {
                context_window: 100
            })
        );
        receiver.finish_write();
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
    }

    #[test]
    fn route_outbox_reservation_returns_slot_on_preparation_failure() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let mut held = sender.reserve_route_outbox().unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        assert!(matches!(
            sender.send_route_reserved(
                crate::CacheUsageSnapshot::default().event(9),
                Some(RouteUsageOrigin::Usage {
                    context_window: 100
                }),
                &mut held
            ),
            Err(SessionSendError::Budget(_))
        ));
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 2);
        drop(held);
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
        drop((pressure, receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn route_usage_queue_layout() {
        assert_eq!(
            std::mem::size_of::<super::QueuedEvent>(),
            std::mem::size_of::<super::SessionEvent>()
        );
    }

    #[tokio::test]
    async fn route_usage_origin_stays_with_its_event() {
        use super::*;

        for reliable in [false, true] {
            let (sender, mut receiver) = session_event_channel();
            let sender = if reliable {
                sender.with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(32, 8192)))
            } else {
                sender
            };
            sender
                .send(crate::CacheUsageSnapshot::default().event(7))
                .unwrap();
            sender
                .send_route_window(SessionEvent::ModelWindows {
                    context_window: 100,
                    context_window_known: true,
                    max_completion_tokens: 10,
                })
                .unwrap();
            sender
                .send_route_usage(crate::CacheUsageSnapshot::default().event(9), 100)
                .unwrap();
            sender
                .send(crate::CacheUsageSnapshot::default().event(11))
                .unwrap();

            assert!(matches!(
                receiver.recv().await,
                Some(SessionEvent::Usage { used_tokens: 7, .. })
            ));
            assert_eq!(receiver.last_usage_origin(), None);
            receiver.finish_write();
            assert!(matches!(
                receiver.try_recv(),
                Ok(SessionEvent::ModelWindows {
                    context_window: 100,
                    ..
                })
            ));
            assert_eq!(receiver.last_usage_origin(), Some(RouteUsageOrigin::Window));
            receiver.finish_write();
            assert!(matches!(
                receiver.recv().await,
                Some(SessionEvent::Usage { used_tokens: 9, .. })
            ));
            assert_eq!(
                receiver.last_usage_origin(),
                Some(RouteUsageOrigin::Usage {
                    context_window: 100
                })
            );
            receiver.finish_write();
            assert!(matches!(
                receiver.try_recv(),
                Ok(SessionEvent::Usage {
                    used_tokens: 11,
                    ..
                })
            ));
            assert_eq!(receiver.last_usage_origin(), None);
            receiver.finish_write();
            drop(receiver);
            assert!(matches!(
                sender.send_route_usage(crate::CacheUsageSnapshot::default().event(13), 100),
                Err(SessionSendError::Closed(SessionEvent::Usage {
                    used_tokens: 13,
                    ..
                }))
            ));
        }
    }

    #[tokio::test]
    async fn route_usage_reliable_admission_keeps_marker_and_original_on_rejection() {
        use super::*;

        let budget = ContentBudget::new(100, 32768);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        assert!(matches!(
            sender.send_route_usage(crate::CacheUsageSnapshot::default().event(9), 100),
            Err(SessionSendError::Budget(SessionEvent::Usage {
                used_tokens: 9,
                ..
            }))
        ));
        assert!(receiver.try_recv().is_err());
        drop(pressure);

        sender
            .send_route_usage(crate::CacheUsageSnapshot::default().event(9), 100)
            .unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(SessionEvent::Usage { used_tokens: 9, .. })
        ));
        assert_eq!(
            receiver.last_usage_origin(),
            Some(RouteUsageOrigin::Usage {
                context_window: 100
            })
        );
        let token = receiver.last_write_token().expect("reliable write token");
        receiver.finish_write_token(token);
        drop((receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn output_check_preserves_unfit_classification_and_original_event() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 32768,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let pinned = budget.try_reserve(0, 128).unwrap();
        let baseline = budget.snapshot();
        let text = String::from("unfit block");
        let identity = text.as_ptr();
        let (result, cannot_fit) = sender.send_reliable_output(
            SessionEvent::ToolOutputDelta {
                call_id: "call".into(),
                name: "bash".into(),
                text,
            },
            Some(&pinned),
            0,
        );
        assert!(cannot_fit);
        let SessionSendError::Budget(SessionEvent::ToolOutputDelta { text, .. }) =
            result.unwrap_err()
        else {
            panic!("original budget event");
        };
        assert_eq!(text.as_ptr(), identity);
        assert_eq!(text, "unfit block");
        assert_eq!(budget.snapshot(), baseline);
        assert!(receiver.try_recv().is_err());
        assert!(!sender.budget_failed());
        drop((pinned, receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn full_budget_error_slot_keeps_terminal_receipt_and_success_leaves_slot_empty() {
        use super::*;
        use std::future::Future;
        use std::task::Poll;
        let budget = ContentBudget::new(100, 32768);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let hold = budget.try_reserve(0, 128).unwrap();
        let (written, receipt) = tools::TerminalPresentation::channel(Some(hold));
        let call_id = String::from("terminal-call");
        let terminal_id = String::from("terminal-ref");
        let identity = (call_id.as_ptr(), terminal_id.as_ptr());
        let event = SessionEvent::ToolTerminalAvailable {
            call_id,
            terminal_id,
            written,
        };
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        let full = budget.snapshot();
        let mut failure = None;
        assert!(matches!(
            sender.prepare_event(event, &mut failure),
            Err(SessionSendFailure::Budget)
        ));
        assert_eq!(budget.snapshot(), full);
        assert!(
            !sender.budget_failed(),
            "classification does not change the stop signal"
        );
        assert!(receiver.try_recv().is_err());
        let (written, call_id, terminal_id) = {
            let mut settled = std::pin::pin!(receipt.settled());
            std::future::poll_fn(|cx| {
                assert!(settled.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let SessionSendError::Budget(event) = failure.take().unwrap() else {
                panic!("budget event retained");
            };
            let SessionEvent::ToolTerminalAvailable {
                call_id,
                terminal_id,
                ..
            } = &event
            else {
                panic!("original terminal event");
            };
            assert_eq!((call_id.as_ptr(), terminal_id.as_ptr()), identity);
            drop(pressure);
            let prepared = sender.prepare_event(event, &mut failure).unwrap();
            assert!(failure.is_none());
            prepared.send(&mut failure).unwrap();
            assert!(failure.is_none());
            let SessionEvent::ToolTerminalAvailable {
                call_id,
                terminal_id,
                written,
            } = receiver.recv().await.unwrap()
            else {
                panic!("original terminal event delivered");
            };
            assert_eq!((call_id.as_ptr(), terminal_id.as_ptr()), identity);
            std::future::poll_fn(|cx| {
                assert!(settled.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            written.confirm(tools::TerminalPresentationStatus::Written);
            assert_eq!(
                settled.await,
                Some(tools::TerminalPresentationStatus::Written)
            );
            (written, call_id, terminal_id)
        };
        drop((call_id, terminal_id));
        receiver.finish_write_token(receiver.last_write_token().unwrap());
        drop((written, receiver, sender, admission));
        assert_eq!(
            budget.snapshot().bytes,
            128,
            "receipt remains an actual owner"
        );
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn failed_send_keeps_exact_barrier_and_owner_until_actual_confirmation() {
        use super::*;
        let budget = ContentBudget::new(8, 4096);
        let (receipt, mut waiter) = OutputBarrierReceipt::channel(Some(&budget)).unwrap();
        let identity = Arc::as_ptr(&receipt.state);
        let held = budget.snapshot();
        let (sender, receiver) = session_event_channel();
        drop(receiver);
        let SessionSendError::Closed(SessionEvent::OutputBarrier { receipt }) = sender
            .send(SessionEvent::OutputBarrier { receipt })
            .unwrap_err()
        else {
            panic!("closed barrier returned intact");
        };
        assert_eq!(Arc::as_ptr(&receipt.state), identity);
        assert_eq!(budget.snapshot(), held);
        assert_eq!(receipt.state.receipts.load(Ordering::Acquire), 1);
        assert_eq!(
            waiter.receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        receipt.confirm();
        drop(receipt);
        waiter.wait().await.unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn prepared_send_failure_returns_exact_event_and_rolls_back_once() {
        use super::*;
        let budget = ContentBudget::new(100, 32768);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 32,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let baseline = budget.snapshot();
        let text = String::from("prepared rollback");
        let identity = text.as_ptr();
        let mut failure = None;
        let prepared = sender
            .prepare_event(SessionEvent::TextDelta { text }, &mut failure)
            .unwrap();
        assert!(failure.is_none());
        assert!(budget.snapshot().bytes > baseline.bytes);
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 1);
        // Exercise the actual tx.send error after preparation, without receiver
        // Drop clearing all outstanding slots before the prepared owner rolls back.
        receiver.rx.close();
        assert_eq!(prepared.send(&mut failure), Err(SessionSendFailure::Closed));
        let SessionSendError::Closed(SessionEvent::TextDelta { text }) = failure.take().unwrap()
        else {
            panic!("closed prepared event returned intact");
        };
        assert_eq!(text.as_ptr(), identity);
        assert_eq!(text, "prepared rollback");
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 0);
        assert_eq!(budget.snapshot(), baseline);
        drop(text);
        assert_eq!(budget.snapshot(), baseline);
        assert!(receiver.try_recv().is_err());
        drop((receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn send_error_layout_metadata() {
        assert!(std::mem::size_of::<super::SessionSendFailure>() <= std::mem::size_of::<usize>());
        println!(
            "task8w_layout event={} error={} failure={}",
            std::mem::size_of::<super::SessionEvent>(),
            std::mem::size_of::<super::SessionSendError>(),
            std::mem::size_of::<super::SessionSendFailure>()
        );
    }

    #[tokio::test]
    async fn child_receiver_discards_only_unforwarded_terminal_references() {
        use super::*;
        use std::time::Duration;
        let (sender, mut receiver) = session_event_channel();
        receiver.discard_unforwarded_child_terminals_on_drop();
        let (queued_ack, queued) = tools::TerminalPresentation::channel(None);
        let (dequeued_ack, dequeued) = tools::TerminalPresentation::channel(None);
        sender
            .send(SessionEvent::ToolTerminalAvailable {
                call_id: "dequeued".into(),
                terminal_id: "one".into(),
                written: dequeued_ack,
            })
            .unwrap();
        let owned_by_consumer = receiver.recv().await.unwrap();
        sender
            .send(SessionEvent::ToolTerminalAvailable {
                call_id: "queued".into(),
                terminal_id: "two".into(),
                written: queued_ack,
            })
            .unwrap();
        drop(receiver);
        assert_eq!(
            queued.settled().await,
            Some(tools::TerminalPresentationStatus::Discarded)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), dequeued.settled())
                .await
                .is_err(),
            "a dequeued reference may already be in a writer and cannot be discarded"
        );
        drop(owned_by_consumer);
        assert_eq!(dequeued.settled().await, None);
    }
    use super::*;

    #[tokio::test]
    async fn output_barrier_credit_survives_until_the_receiver_is_consumed() {
        let budget = ContentBudget::new(8, 4096);
        let (receipt, receiver) = OutputBarrierReceipt::channel(Some(&budget)).unwrap();
        receipt.confirm();
        drop(receipt);
        assert!(
            budget.snapshot().bytes > 0,
            "the unconsumed receiver still owns channel memory"
        );
        assert!(receiver.wait().await.is_ok());
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn output_barrier_sampling_waits_for_the_last_state_reference() {
        let budget = ContentBudget::new(8, 4096);
        let (receipt, waiter) = OutputBarrierReceipt::channel(Some(&budget)).unwrap();
        // Keep exactly the Arc that can outlive the final receipt's Drop body.
        let last_reference = receipt.state.clone();
        receipt.confirm();
        drop(receipt);
        assert_eq!(last_reference.receipts.load(Ordering::Acquire), 0);
        let mut sampling = Box::pin(waiter.wait_for_refund_for_test());
        tokio::select! {
            biased;
            result = &mut sampling => panic!("sampling resumed before refund: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(budget.snapshot().bytes, 1024);
        drop(last_reference);
        tokio::time::timeout(Duration::from_secs(1), sampling)
            .await
            .expect("last state reference dropped")
            .expect("confirmed barrier");
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn output_barrier_sampling_rejects_abandonment_even_after_refund() {
        let budget = ContentBudget::new(8, 4096);
        let (receipt, waiter) = OutputBarrierReceipt::channel(Some(&budget)).unwrap();
        drop(receipt);
        assert_eq!(waiter.wait_for_refund_for_test().await, Err(()));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn output_barrier_does_not_resume_while_receipt_owners_remain() {
        let budget = ContentBudget::new(8, 4096);
        let (receipt, receiver) = OutputBarrierReceipt::channel(Some(&budget)).unwrap();
        receipt.confirm();
        let mut waiter = Box::pin(receiver.wait());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), &mut waiter)
                .await
                .is_err(),
            "sampling must wait until every receipt owner has returned its budget"
        );
        drop(receipt);
        assert!(waiter.await.is_ok());
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn output_barrier_fails_only_when_the_last_unconfirmed_receipt_is_dropped() {
        let budget = ContentBudget::new(8, 4096);
        let (receipt, mut waiter) = OutputBarrierReceipt::channel(Some(&budget)).unwrap();
        let forwarded = receipt.clone();
        drop(receipt);
        assert_eq!(
            waiter.receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        drop(forwarded);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter.wait())
                .await
                .expect("the last consumer disappeared")
                .is_err()
        );
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn cancelled_output_barrier_keeps_sender_memory_charged() {
        let budget = ContentBudget::new(8, 4096);
        let (receipt, receiver) = OutputBarrierReceipt::channel(Some(&budget)).unwrap();
        let task = tokio::spawn(async move { receiver.wait().await });
        task.abort();
        let _ = task.await;
        assert!(
            budget.snapshot().bytes > 0,
            "an in-flight sender still owns the barrier"
        );
        drop(receipt);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn prepaid_queue_drop_retains_content_owner_without_written_receipt() {
        let budget = ContentBudget::new(32, 65536);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 0,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let event = SessionEvent::PromptQueueState {
            running_prompt_id: Some("accepted".into()),
            running_key: None,
            queued: vec![],
        };
        let mut funding = None;
        sender
            .prepare_queue_funding(None, &event, 2, event_payload_bytes(&event))
            .unwrap()
            .unwrap()
            .commit(&mut funding);
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 2);
        let current = funding.as_mut().unwrap();
        let source = current
            .workspace
            .take(1, event_payload_bytes(&event))
            .unwrap();
        let mut failure = None;
        sender
            .send_queue_prepaid(event.clone(), source, current, &mut failure)
            .unwrap();
        assert_eq!(
            sender.shared.outbox.lock().unwrap().items,
            2,
            "funding transfers to inflight without another charge"
        );
        drop(receiver.try_recv().unwrap());
        receiver.finish_write();
        assert_eq!(
            sender.shared.outbox.lock().unwrap().items,
            1,
            "recv retires only the sent slot, preserving the future obligation"
        );
        let before = budget.snapshot();
        let pending = sender
            .prepare_queue_funding(None, &event, 1, 0)
            .unwrap()
            .unwrap();
        assert_eq!(sender.shared.outbox.lock().unwrap().items, 2);
        drop(pending);
        assert_eq!(
            sender.shared.outbox.lock().unwrap().items,
            1,
            "abandoned preparation refunds exactly its own open slot"
        );
        assert_eq!(budget.snapshot(), before);
        drop(receiver);
        assert!(sender.prepare_queue_funding(None, &event, 2, 0).is_err());
        assert!(
            budget.snapshot().bytes > 0,
            "transport Drop cannot refund the actor's actual future-state owner"
        );
        drop(funding);
        drop((sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }

    #[test]
    fn queue_funding_rejects_workspace_from_another_policy_budget() {
        use super::*;
        let first = ContentBudget::new(32, 65536);
        let second = ContentBudget::new(32, 65536);
        let first_admission = super::super::EventProcessingAdmission::new(first.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 64,
                retained_growth: 0,
            }
        })
        .unwrap();
        let second_admission =
            super::super::EventProcessingAdmission::new(second.clone(), |_, _| {
                super::super::EventProcessingEstimate {
                    workspace_items: 0,
                    workspace_bytes: 128,
                    retained_growth: 0,
                }
            })
            .unwrap();
        let (sender, receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            first.clone(),
            first_admission.clone(),
        ));
        let event = SessionEvent::PromptQueueState {
            running_prompt_id: Some("synthetic".into()),
            running_key: None,
            queued: vec![],
        };
        let mut funding = None;
        sender
            .prepare_queue_funding(None, &event, 1, 0)
            .unwrap()
            .unwrap()
            .commit(&mut funding);
        let slots = sender.shared.outbox.lock().unwrap().items;
        let before_first = first.snapshot();
        let before_second = second.snapshot();
        let switched = sender
            .clone()
            .with_policy(EventDeliveryPolicy::ReliablePrepared(
                second.clone(),
                second_admission.clone(),
            ));
        assert!(switched
            .prepare_queue_funding(funding.as_ref(), &event, 2, 0)
            .is_err());
        assert_eq!(sender.shared.outbox.lock().unwrap().items, slots);
        assert_eq!(first.snapshot(), before_first);
        assert_eq!(second.snapshot(), before_second);
        drop((
            funding,
            receiver,
            sender,
            switched,
            first_admission,
            second_admission,
        ));
        assert_eq!(first.snapshot().bytes, 0);
        assert_eq!(second.snapshot().bytes, 0);
    }

    #[test]
    fn prepared_source_rejects_hidden_display_and_image_storage_before_enqueue() {
        let budget = ContentBudget::new(16, 4096);
        let admission = super::super::EventProcessingAdmission::new(budget.clone(), |_, _| {
            super::super::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 0,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let baseline = budget.snapshot().bytes;
        let display = SessionEvent::ToolStarted {
            call_id: "call".into(),
            name: "read_file".into(),
            summary: "read".into(),
            display: Some(ToolDisplayData::Read(tools::ReadDisplay {
                path: "file".into(),
                start_line: 0,
                total_lines: 1,
                content: "private body".repeat(2048),
                truncated: false,
            })),
        };
        assert!(
            matches!(sender.send(display), Err(SessionSendError::Budget(_))),
            "full display storage must be admitted before enqueue"
        );
        let queue = SessionEvent::PromptQueueState {
            running_prompt_id: None,
            running_key: None,
            queued: vec![QueuedPromptView {
                prompt_id: "queued".into(),
                preview: "image".into(),
                text: "image".into(),
                kind: QueuedKind::Prompt,
                inject: false,
                leased: false,
                image_spans: vec![ImageSpan {
                    id: "image".into(),
                    start: 0,
                    end: 5,
                    placeholder: "image".into(),
                    image: protocol::ImageRef::Url {
                        url: "https://host/".repeat(2048),
                    },
                }],
            }],
        };
        assert!(
            matches!(sender.send(queue), Err(SessionSendError::Budget(_))),
            "queued image storage must be admitted before enqueue"
        );
        assert!(receiver.try_recv().is_err());
        assert_eq!(budget.snapshot().bytes, baseline);
        drop((receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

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

#[cfg(test)]
#[test]
fn pc_observe_route_roundtrip() {
    let cache = CacheUsageSnapshot {
        last_input_tokens: Some(100),
        last_cached_input_tokens: Some(25),
        total_input_tokens: 400,
        total_cached_input_tokens: 100,
        ..Default::default()
    };
    let (tx, mut rx) = session_event_channel();
    tx.send(cache.event(101)).unwrap();
    let held = tx.reserve_route_outbox().unwrap().unwrap();
    tx.prepare_route_refresh(
        sampler::ModelWindows {
            context_window: 2048,
            context_window_known: true,
            max_completion_tokens: 512,
        },
        Some(101),
        cache,
        held,
    )
    .unwrap()
    .publish()
    .unwrap();
    for origin in [
        None,
        Some(RouteUsageOrigin::Usage {
            context_window: 2048,
        }),
    ] {
        if origin.is_some() {
            assert!(matches!(
                rx.try_recv().unwrap(),
                SessionEvent::ModelWindows { .. }
            ));
        }
        let event = rx.try_recv().unwrap();
        assert_eq!(event.usage(), Some((101, cache)));
        assert_eq!(rx.last_usage_origin(), origin);
        rx.finish_write();
    }
}
