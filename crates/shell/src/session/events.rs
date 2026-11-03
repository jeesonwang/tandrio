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
        // Returning from this function permits sampling, so refund the last
        // shared owner before making the result visible to that caller.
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

struct OutputBudgetCheck<'a> {
    pinned: &'a ContentReservation,
    cannot_fit: bool,
}

/// A preallocated source is consumed on either failure; callers only need its
/// classification, not another large owned event in the error value.
pub(crate) enum ReservedSendError {
    Closed,
    Budget,
}
impl ReservedSendError {
    pub(crate) fn is_budget(&self) -> bool {
        matches!(self, Self::Budget)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOperation {
    Compacting,
    Rewinding,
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
    source: Option<Arc<PresentationSource>>,
    reservations: Vec<ContentReservation>,
    processing: Option<super::processing::ProcessingClaim>,
    outbox_items: usize,
    outbox_bytes: usize,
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
    extra: ContentReservation,
    outbox: QueueOutbox,
}
impl PreparedQueueFunding {
    pub(crate) fn commit(mut self, slot: &mut Option<QueueFunding>) {
        self.workspace.supply(self.extra);
        if let Some(funding) = slot {
            funding.outbox.items += std::mem::take(&mut self.outbox.items);
            funding.outbox.bytes += std::mem::take(&mut self.outbox.bytes);
        } else {
            *slot = Some(QueueFunding {
                workspace: self.workspace,
                outbox: self.outbox,
            });
        }
    }
}

pub(crate) struct PreparedSessionEvent {
    sender: SessionEventSender,
    event: Option<SessionEvent>,
    inflight: Option<Inflight>,
}
impl PreparedSessionEvent {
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
    pub(crate) fn send(mut self) -> Result<(), SessionSendError> {
        let event = self.event.take().expect("prepared event");
        if self.inflight.is_none() {
            return self.sender.send(event);
        }
        let closed = self
            .sender
            .shared
            .closed
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(SessionSendError::Closed(event));
        }
        match self.sender.tx.send(event) {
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
                    }
                }
                self.sender
                    .shared
                    .inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(inflight);
                drop(closed);
                if let Some(presentation) = presentation {
                    presentation.commit();
                }
                Ok(())
            }
            Err(error) => Err(SessionSendError::Closed(error.0)),
        }
    }
}
impl Drop for PreparedSessionEvent {
    fn drop(&mut self) {
        if let Some(inflight) = self.inflight.take() {
            self.sender
                .release_outbox(inflight.outbox_items, inflight.outbox_bytes);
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

struct DeliveryShared {
    generation: AtomicU64,
    completions: Mutex<Option<Box<CompletionEntry>>>,
    receiver_dropped: AtomicBool,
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
    source: Option<Arc<PresentationSource>>,
    invalid_scope: bool,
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
    rx: mpsc::UnboundedReceiver<SessionEvent>,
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
        generation: AtomicU64::new(0),
        completions: Mutex::new(None),
        receiver_dropped: AtomicBool::new(false),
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
            invalid_scope: false,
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
            discard_unforwarded_child_terminals: false,
            pending_content: VecDeque::new(),
        },
    )
}

impl SessionEventSender {
    /// Internal replies keep the full business outcome. ACP's event stream
    /// needs only its existing bounded parent notice, plus the terminal class.
    pub(crate) fn send_turn_ended(&self, prompt_id: &str, outcome: &TurnOutcome) -> Result<(), ()> {
        let prepared = matches!(
            &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
            EventDeliveryPolicy::ReliablePrepared(_, _)
                | EventDeliveryPolicy::ReliableCompletion(_, _)
        );
        if !prepared {
            return self
                .send(SessionEvent::TurnEnded {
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
        self.send(SessionEvent::TurnEnded {
            prompt_id: prompt_id.to_owned(),
            outcome,
        })
        .map_err(|_| ())
    }

    pub(crate) fn prepare_completion(&self, prompt_id: &str) -> Result<PreparedCompletion, ()> {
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
                })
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
            _metadata: metadata,
            next: entries.take(),
        }));
        Ok(PreparedCompletion {
            shared: Arc::downgrade(&self.shared),
            id: Some(id),
        })
    }
    pub(crate) fn finish_before_start(&self, prompt_id: &str) {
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
    ) -> Result<Option<protocol::ContentReservation>, String> {
        if !self.is_reliable() {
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
        let bytes = count.saturating_mul(
            identity
                .source_bytes()
                .saturating_mul(2)
                .saturating_add(128)
                .saturating_mul(20)
                .saturating_add(4 * std::mem::size_of::<protocol::NativeAssistantDisplay>()),
        );
        let hold = self
            .budget()
            .map(|budget| {
                budget
                    .try_reserve(0, bytes)
                    .map_err(|_| "content budget exceeded".to_string())
            })
            .transpose()?;
        for item in items {
            if let protocol::ConversationItem::Assistant(a) = item {
                a.display = Some(identity.claim_native_assistant()?);
            }
        }
        Ok(hold)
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
        self.prepare_reliable(event, carried, None, None, false)?
            .send()
    }

    pub(crate) fn send_reliable_output(
        &self,
        event: SessionEvent,
        pinned: Option<&ContentReservation>,
    ) -> (Result<(), SessionSendError>, bool) {
        let Some(pinned) = pinned.filter(|_| self.is_reliable()) else {
            return (self.send(event), false);
        };
        let mut check = OutputBudgetCheck {
            pinned,
            cannot_fit: false,
        };
        let result = self
            .prepare_reliable_with_output_check(
                event,
                Vec::new(),
                None,
                None,
                false,
                Some(&mut check),
            )
            .and_then(PreparedSessionEvent::send);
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
    ) -> Result<PreparedSessionEvent, SessionSendError> {
        if !self.is_reliable() {
            return self.prepare_event(event);
        }
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut source = self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .source_for_turn(prompt_id);
        // Bound decimal epoch serialization for child fanout even when the
        // eventual commit crosses a digit boundary or advances more than once.
        source.history_epoch = u64::MAX;
        let hold = match policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => {
                let bytes = PresentationSource::bytes(&source).saturating_add(
                    std::mem::size_of::<PresentationSource>() + 2 * std::mem::size_of::<usize>(),
                );
                match budget.try_reserve(0, bytes) {
                    Ok(hold) => Some(hold),
                    Err(_) => return Err(SessionSendError::Budget(event)),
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
        provisional.prepare_event(event)
    }

    /// Reserve a notification before the operation's durable commit. Its Drop
    /// returns the uncommitted outbox slot and source/processing owners.
    pub(crate) fn prepare_event(
        &self,
        event: SessionEvent,
    ) -> Result<PreparedSessionEvent, SessionSendError> {
        if self.is_reliable() {
            self.prepare_reliable(event, Vec::new(), None, None, false)
        } else {
            Ok(PreparedSessionEvent {
                sender: self.clone(),
                event: Some(event),
                inflight: None,
            })
        }
    }

    pub(crate) fn prepare_event_reserved(
        &self,
        event: SessionEvent,
        source: Option<ContentReservation>,
    ) -> Result<PreparedSessionEvent, SessionSendError> {
        if self.is_reliable() {
            self.prepare_reliable(event, source.into_iter().collect(), None, None, false)
        } else {
            self.prepare_event(event)
        }
    }

    fn prepare_reliable(
        &self,
        event: SessionEvent,
        carried: Vec<ContentReservation>,
        inherited_workspace: Option<Arc<protocol::ContentWorkspace>>,
        inherited_presentation: Option<Arc<super::EventPresentation>>,
        prepaid_outbox: bool,
    ) -> Result<PreparedSessionEvent, SessionSendError> {
        self.prepare_reliable_with_output_check(
            event,
            carried,
            inherited_workspace,
            inherited_presentation,
            prepaid_outbox,
            None,
        )
    }

    fn prepare_reliable_with_output_check(
        &self,
        mut event: SessionEvent,
        carried: Vec<ContentReservation>,
        inherited_workspace: Option<Arc<protocol::ContentWorkspace>>,
        inherited_presentation: Option<Arc<super::EventPresentation>>,
        prepaid_outbox: bool,
        mut output_check: Option<&mut OutputBudgetCheck<'_>>,
    ) -> Result<PreparedSessionEvent, SessionSendError> {
        // The provider can borrow manager state or read one bounded metadata
        // file. It runs before every delivery/retained/completion lock.
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if self.invalid_scope {
            return Err(SessionSendError::Budget(event));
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
                            Err(()) => return Err(SessionSendError::Budget(event)),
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
                    return Err(SessionSendError::Budget(event));
                }
                let bytes = PresentationSource::bytes(&source.source).saturating_add(
                    std::mem::size_of::<PresentationSource>() + 2 * std::mem::size_of::<usize>(),
                );
                let Ok(hold) = budget.try_reserve(0, bytes) else {
                    return Err(SessionSendError::Budget(event));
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
                        return Err(SessionSendError::Budget(event));
                    };
                    prepared_child = match admission.prepare(&event, snapshot) {
                        Ok(claim) => claim,
                        Err(()) => return Err(SessionSendError::Budget(event)),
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
                Err(()) => return Err(SessionSendError::Budget(event)),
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
            return Err(SessionSendError::Closed(event));
        }
        if inherited_workspace.as_ref().is_some_and(|workspace| {
            self.budget()
                .as_ref()
                .is_none_or(|budget| !workspace.belongs_to(budget))
        }) {
            return Err(SessionSendError::Budget(event));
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
                &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
                EventDeliveryPolicy::ReliablePrepared(_, _)
                    | EventDeliveryPolicy::ReliableCompletion(_, _)
            )
        {
            return Err(SessionSendError::Budget(event));
        }
        if let Some(lease) = &completion {
            let entry = lease.entry.as_ref().expect("completion owner");
            let workspace = &entry.workspace;
            if entry.presentation.is_some() {
                presentation = entry.presentation.clone();
            }
            let policy = self.shared.policy.lock().unwrap_or_else(|e| e.into_inner());
            let terminal_bytes = |event: &SessionEvent| match &*policy {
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
                    _ => return Err(SessionSendError::Budget(event)),
                }
                if ensure_terminal(&event).is_err() {
                    return Err(SessionSendError::Budget(event));
                }
            }
        }
        let bytes = if matches!(
            *self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
            EventDeliveryPolicy::Reliable(_)
        ) {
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
                Err(_) => return Err(SessionSendError::Budget(event)),
            }
        } else if control && bytes == 0 {
            Vec::new()
        } else if let Some(budget) = self.budget().as_ref() {
            match budget.try_reserve(1, bytes) {
                Ok(reservation) => vec![reservation],
                Err(_) => return Err(SessionSendError::Budget(event)),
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
            let policy = self.shared.policy.lock().unwrap_or_else(|e| e.into_inner());
            match &*policy {
                EventDeliveryPolicy::ReliablePrepared(budget, admission) => {
                    match admission.prepare_source(&event, presentation, source.as_deref()) {
                        Ok(claim) => claim,
                        Err(failure) => {
                            if let Some(check) = output_check.as_mut() {
                                // Earlier claims can change the estimate even
                                // when their predicted growth is zero. Wait
                                // for all of them before classifying this
                                // observer's own unavoidable reservation.
                                check.cannot_fit = failure.pending_growth == 0
                                    && failure.pending_claims == 0
                                    && check.pinned.belongs_to(budget)
                                    && check
                                        .pinned
                                        .bytes()
                                        .saturating_add(failure.error.requested_bytes)
                                        > failure.error.max_bytes;
                            }
                            return Err(SessionSendError::Budget(event));
                        }
                    }
                }
                _ => None,
            }
        };
        if !prepaid_outbox && !self.acquire_outbox(control, 1, bytes) {
            return Err(SessionSendError::Budget(event));
        }
        Ok(PreparedSessionEvent {
            sender: self.clone(),
            event: Some(event),
            inflight: Some(Inflight {
                source,
                reservations,
                processing,
                outbox_items: 1,
                outbox_bytes: bytes,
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
        let Some(budget) = self.queue_budget() else {
            return Ok(None);
        };
        let bytes = event_payload_bytes(sample);
        let processing = match &*self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()) {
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
            Some(current) => current.workspace.clone(),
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
            extra,
            outbox: QueueOutbox {
                shared: Arc::downgrade(&self.shared),
                items: extra_items,
                bytes: extra_bytes,
            },
        }))
    }

    pub(crate) fn send_queue_prepaid(
        &self,
        event: SessionEvent,
        source: ContentReservation,
        funding: &mut QueueFunding,
    ) -> Result<(), SessionSendError> {
        let bytes = event_payload_bytes(&event);
        if funding.outbox.items == 0 || funding.outbox.bytes < bytes {
            return Err(SessionSendError::Budget(event));
        }
        // The prepared event owns this slot after success; rollback leaves the
        // actor's future obligation intact when preparation fails.
        let prepared = protocol::with_content_workspace_sync(Some(&funding.workspace), || {
            self.prepare_reliable(event, vec![source], None, None, true)
        })?;
        funding.outbox.items -= 1;
        funding.outbox.bytes -= bytes;
        prepared.send()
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

    pub(crate) fn prepare_notice_source(
        &self,
        workspace: Option<&Arc<protocol::ContentWorkspace>>,
    ) -> Result<Option<Arc<PresentationSource>>, ()> {
        let policy = self
            .shared
            .policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match policy {
            EventDeliveryPolicy::ReliablePrepared(budget, _)
            | EventDeliveryPolicy::ReliableCompletion(budget, _) => {
                if workspace.is_some_and(|workspace| !workspace.belongs_to(&budget)) {
                    return Err(());
                }
                protocol::with_content_workspace_sync(workspace, || {
                    EventSourceAccess(Arc::downgrade(&self.shared)).snapshot(&budget)
                })
                .map(Some)
            }
            _ => Ok(None),
        }
    }

    /// The caller has paid the independent outer clone before constructing it.
    /// Its exact source token carries the same processing workspace onward.
    pub(crate) fn send_prepaid(
        &self,
        event: SessionEvent,
        workspace: Arc<protocol::ContentWorkspace>,
        source: ContentReservation,
        source_snapshot: Option<Arc<PresentationSource>>,
    ) -> Result<(), SessionSendError> {
        self.send_prepaid_with_presentation(event, workspace, source, None, source_snapshot)
    }
    pub(crate) fn send_prepaid_with_presentation(
        &self,
        event: SessionEvent,
        workspace: Arc<protocol::ContentWorkspace>,
        source: ContentReservation,
        presentation: Option<Arc<super::EventPresentation>>,
        source_snapshot: Option<Arc<PresentationSource>>,
    ) -> Result<(), SessionSendError> {
        let Some(tx) = self.tx.upgrade() else {
            return Err(SessionSendError::Closed(event));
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
            .prepare_reliable(event, vec![source], Some(workspace), presentation, false)?
            .send()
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

    /// Carry the caller's source reservation without inheriting a processing
    /// workspace. Ordinary events still run their normal Prepared estimator.
    pub(crate) fn send_reserved(
        &self,
        event: SessionEvent,
        source: Option<ContentReservation>,
    ) -> Result<(), ReservedSendError> {
        let Some(tx) = self.tx.upgrade() else {
            return Err(ReservedSendError::Closed);
        };
        SessionEventSender {
            source: None,
            invalid_scope: false,
            tx,
            pending_tool_output_cost: self.pending_tool_output_cost.clone(),
            max_pending_tool_output_cost: self.max_pending_tool_output_cost,
            shared: Arc::clone(&self.shared),
        }
        .prepare_event_reserved(event, source)
        .and_then(PreparedSessionEvent::send)
        .map_err(|error| match error {
            SessionSendError::Closed(_) => ReservedSendError::Closed,
            SessionSendError::Budget(_) => ReservedSendError::Budget,
        })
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
        if let Some((token, _, _, _)) = self.pending_content.pop_front() {
            if self.last_write_token == Some(token)
                && matches!(
                    *self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
                    EventDeliveryPolicy::ReliablePrepared(_, _)
                        | EventDeliveryPolicy::ReliableCompletion(_, _)
                )
            {
                self.last_source = None;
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
            self.pending_content.remove(index);
            if self.last_write_token == Some(token)
                && matches!(
                    *self.shared.policy.lock().unwrap_or_else(|e| e.into_inner()),
                    EventDeliveryPolicy::ReliablePrepared(_, _)
                        | EventDeliveryPolicy::ReliableCompletion(_, _)
                )
            {
                self.last_source = None;
            }
        }
    }

    fn detach_content(&mut self, event: &SessionEvent) {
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
        outbox.items = outbox.items.saturating_sub(inflight.outbox_items);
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
        while let Ok(event) = self.rx.try_recv() {
            if self.discard_unforwarded_child_terminals {
                discard_unforwarded_terminal(&event);
            }
            if !matches!(
                *self
                    .shared
                    .policy
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()),
                EventDeliveryPolicy::Reliable(_)
                    | EventDeliveryPolicy::ReliablePrepared(_, _)
                    | EventDeliveryPolicy::ReliableCompletion(_, _)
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
        | SessionEvent::CommandsChanged { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::SkillInvocationUpdated { .. }
        | SessionEvent::ExtensionOperationUpdated { .. }
        | SessionEvent::McpServersUpdated { .. }
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::ToolPhaseChanged { .. }
        | SessionEvent::InteractionOpened { .. }
        | SessionEvent::InteractionClosed { .. }
        | SessionEvent::SubagentStatusChanged { .. } => true,
        // Prompt text, queue bodies, and subagent status carry payload. They
        // are not exempted by labeling them control events.
        SessionEvent::TextDelta { .. }
        | SessionEvent::ReasoningDelta { .. }
        | SessionEvent::ToolCallWriting { .. }
        | SessionEvent::ToolCallPrepared { .. }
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
        | SessionEvent::SubagentUpdated { .. } => false,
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
        SessionEvent::TurnEnded { prompt_id, outcome }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => prompt_id.capacity().saturating_add(match outcome {
            TurnOutcome::Completed { final_text } => final_text.capacity(),
            TurnOutcome::Error { message } | TurnOutcome::RejectedInteraction { message, .. } => {
                message.capacity()
            }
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
        SessionEvent::SubagentUpdated { snapshot: d } => d.agent_id.capacity().saturating_add(
            [
                &d.submission_id,
                &d.session_path,
                &d.message,
                &d.task_line,
                &d.activity_name,
                &d.activity_summary,
                &d.reload_failure,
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
            event,
            ..
        } => agent_id
            .capacity()
            .saturating_add(owner.as_ref().map_or(0, source))
            .saturating_add(event_payload_bytes(event)),
        // These have no content output; their operation/lifecycle owner already
        // exists. They must remain deliverable under content pressure.
        SessionEvent::ConfigCommitted { .. }
        | SessionEvent::Stopped { .. }
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::ForkBarrier { .. }
        | SessionEvent::OutputBarrier { .. }
        | SessionEvent::HistoryPosition { .. }
        | SessionEvent::StreamStarted
        | SessionEvent::Retrying { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ModelWindows { .. }
        | SessionEvent::OperationStarted { .. }
        | SessionEvent::OperationFinished { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::ImagesOmitted => return 0,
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
    }
}

fn legacy_event_payload_bytes(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::CommandsChanged { .. } => event_payload_bytes(event),
        SessionEvent::TurnEnded { prompt_id, outcome }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => prompt_id.len().saturating_add(match outcome {
            TurnOutcome::Completed { final_text } => final_text.len(),
            TurnOutcome::Error { message } | TurnOutcome::RejectedInteraction { message, .. } => {
                message.len()
            }
            TurnOutcome::WaitingUser {
                question_id,
                message,
            } => question_id.len().saturating_add(message.len()),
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
        SessionEvent::SubagentUpdated { snapshot } => subagent_snapshot_bytes(snapshot),
        SessionEvent::SubagentTranscript { event, .. } => legacy_event_payload_bytes(event),
        SessionEvent::StreamStarted
        | SessionEvent::Retrying { .. }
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
        sender
            .send_queue_prepaid(event.clone(), source, current)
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
