//! One live ACP session. The history lease stays inside the chat actor.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::content::{ContentNormalizer, InputCapabilities, WireContent};
use agent_client_protocol::schema::{v1, v2};
use agent_client_protocol::RequestCancellation;
use async_trait::async_trait;
use chat::{ClientContentStore, PromptInsertError};
use shell::{
    ClientTurnCancel, EventWriteToken, SessionCommand, SessionEvent, SessionEventReceiver,
    SessionHandle, StopCause, TurnOutcome,
};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::error::{AcpResult, ProtocolError};
use crate::events::{V1Events, V2Events};
use crate::limits::ServerLimits;
use crate::resources::{OwnedResource, ResourceCleanupError, ResourceId, TurnLease};
use crate::sdk_transport::WriteTicket;
use crate::transport::{ConnectionId, OrderedOutbox, ResourceOwner, RpcToken};

#[path = "session_context.rs"]
mod context;
use context::{LocalInput, LocalReceipt};

pub struct RuntimeSession {
    pub handle: Arc<SessionHandle>,
    pub descriptor: chat::SessionDescriptor,
    pub journal: chat::ProjectionJournal,
}

pub(crate) type PromptReply = Box<
    dyn FnOnce(
            Result<v1::PromptResponse, ProtocolError>,
        ) -> Result<(), agent_client_protocol::Error>
        + Send,
>;

struct PendingReply {
    wire_id: String,
    send: PromptReply,
}

/// Filled with the real session id after `session/new` creates it.
pub(crate) struct SessionPermit {
    pub(crate) subagents: Mutex<Option<Arc<crate::subagents::SubagentProjection>>>,
    id: Arc<Mutex<String>>,
    live: Mutex<bool>,
    interaction: Mutex<Option<std::sync::Weak<crate::interaction::AcpInteraction>>>,
}

impl Default for SessionPermit {
    fn default() -> Self {
        Self {
            id: Arc::new(Mutex::new(String::new())),
            subagents: Mutex::new(None),
            live: Mutex::new(false),
            interaction: Mutex::new(None),
        }
    }
}

impl SessionPermit {
    pub(crate) fn bind(&self, id: String) {
        if id.is_empty() || id == "pending" {
            return;
        }
        *self.id.lock().expect("session permit") = id;
        *self.live.lock().expect("session permit state") = true;
    }

    pub(crate) fn attach_interaction(
        &self,
        interaction: std::sync::Weak<crate::interaction::AcpInteraction>,
    ) {
        *self.interaction.lock().expect("session interaction") = Some(interaction);
    }

    fn close(&self) {
        let mut live = self.live.lock().expect("session permit state");
        *live = false;
        if let Some(interaction) = self
            .interaction
            .lock()
            .expect("session interaction")
            .take()
            .and_then(|interaction| interaction.upgrade())
        {
            interaction.clear_urls();
        }
    }

    pub(crate) fn while_live<T>(&self, operation: impl FnOnce() -> T) -> Option<T> {
        let live = self.live.lock().expect("session permit state");
        if *live {
            Some(operation())
        } else {
            None
        }
    }

    pub(crate) fn id(&self) -> String {
        self.id.lock().expect("session permit").clone()
    }

    pub(crate) fn id_slot(&self) -> Arc<Mutex<String>> {
        Arc::clone(&self.id)
    }
}

pub(crate) struct TurnSlots {
    limit: usize,
    active: AtomicUsize,
}

impl TurnSlots {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            active: AtomicUsize::new(0),
        }
    }

    fn try_acquire(&self) -> bool {
        let mut current = self.active.load(Ordering::SeqCst);
        loop {
            if current >= self.limit {
                return false;
            }
            match self.active.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn release(&self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

type NotificationSink =
    Arc<dyn Fn(&str, serde_json::Value) -> AcpResult<WriteTicket> + Send + Sync>;
type FailedConsumer = (
    SessionEventReceiver,
    Vec<WriteTicket>,
    Option<VecDeque<DequeuedEvent>>,
);
type HistoryDisplays = (
    Option<Arc<PaidBuffer<String>>>,
    Option<Arc<PaidBuffer<String>>>,
);
type V2PromptReply = Box<
    dyn FnOnce(
            Result<v2::PromptResponse, ProtocolError>,
        ) -> Result<(), agent_client_protocol::Error>
        + Send,
>;

#[derive(Clone)]
pub(crate) struct SessionLinks {
    pub notify: NotificationSink,
    pub outbox: OrderedOutbox,
    pub limits: ServerLimits,
    pub content_budget: Arc<protocol::ContentBudget>,
    pub turns: Arc<TurnSlots>,
    pub connection: ConnectionId,
    pub response_gate: Arc<tokio::sync::Mutex<()>>,
    pub close_connection: Arc<dyn Fn() + Send + Sync>,
    pub client_capabilities: Arc<Mutex<serde_json::Value>>,
}

struct PaidBuffer<T> {
    value: T,
    _owner: RootBufferOwner,
}
impl<T> std::ops::Deref for PaidBuffer<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
struct RootBufferOwner {
    retained: shell::EventRetainedOwner,
    _item: protocol::ContentReservation,
}
fn root_buffer_owner(inner: &SessionInner, bytes: usize) -> AcpResult<RootBufferOwner> {
    let item = inner
        .links
        .content_budget
        .try_reserve(1, 0)
        .map_err(|_| ProtocolError::internal("root projection item budget exhausted"))?;
    let mut owner = shell::EventRetainedOwner::new_funded(
        inner.handle.processing_admission(),
        &inner.links.content_budget,
    )
    .map_err(|_| ProtocolError::internal("root projection buffer budget exhausted"))?;
    owner
        .prepare_storage(bytes)
        .map_err(|_| ProtocolError::internal("root projection buffer budget exhausted"))?;
    Ok(RootBufferOwner {
        retained: owner,
        _item: item,
    })
}
fn root_buffer<T>(value: T, mut owner: RootBufferOwner, bytes: usize) -> PaidBuffer<T> {
    owner.retained.replace(bytes);
    PaidBuffer {
        value,
        _owner: owner,
    }
}
fn json_storage(value: &serde_json::Value) -> usize {
    let payload = match value {
        serde_json::Value::String(s) => s.capacity(),
        serde_json::Value::Array(values) => values.iter().fold(
            values
                .capacity()
                .saturating_mul(std::mem::size_of::<serde_json::Value>()),
            |sum, value| sum.saturating_add(json_storage(value)),
        ),
        serde_json::Value::Object(values) => values.iter().fold(0usize, |sum, (key, value)| {
            sum.saturating_add(128)
                .saturating_add(key.capacity())
                .saturating_add(json_storage(value))
        }),
        _ => 0,
    };
    std::mem::size_of::<serde_json::Value>().saturating_add(payload)
}
pub(crate) fn root_buffer_slot() -> usize {
    // One map key and up to two Vec/HashMap slots during geometric growth.
    2 * (std::mem::size_of::<PaidBuffer<serde_json::Value>>()
        + std::mem::size_of::<PendingNeutral>()
        + 128)
        + chat::NATIVE_FALLBACK_DISPLAY_ID_BYTES
}

#[derive(Default)]
struct PendingNeutral {
    preparing: Option<RootBinding>,
    source: Option<Arc<shell::PresentationSource>>,
    start_token: Option<EventWriteToken>,
    terminal_token: Option<EventWriteToken>,
    _key_owner: Option<RootBufferOwner>,
    epoch: Option<u64>,
    start: Option<PaidBuffer<serde_json::Value>>,
    parts: Vec<PaidBuffer<serde_json::Value>>,
    /// The terminal seals the group. Successful rows are removed individually;
    /// the exact failed row (including unknown-commit identity) stays at front.
    rows: Option<VecDeque<PendingNeutralRow>>,
}
struct PendingNeutralRow {
    body: PaidBuffer<serde_json::Value>,
    prepared: Option<crate::projection::PreparedRow>,
}

struct PendingFallback {
    binding: RootBinding,
    text: PaidBuffer<String>,
    id: String,
    history: FallbackHistory,
}
enum FallbackHistory {
    Pending(chat::NativeAppendRequest),
    Complete(chat::NativeAppendReceipt),
}

// Both a soft wait expiry and an incomplete tree receipt leave the resource
// unconfirmed. Keep ordinary worker failures distinct across all waiters.
#[derive(Clone)]
enum CloseWaitError {
    Unconfirmed(ProtocolError),
    Other(ProtocolError),
}

impl CloseWaitError {
    fn into_protocol(self) -> ProtocolError {
        match self {
            Self::Unconfirmed(error) | Self::Other(error) => error,
        }
    }
}

#[derive(Default)]
struct CloseState {
    generation: u64,
    running: bool,
    result: Option<(u64, Result<crate::CleanupReport, CloseWaitError>)>,
}

struct SessionInner {
    close_state: Mutex<CloseState>,
    close_changed: Notify,
    subagents: Mutex<Option<Arc<crate::subagents::SubagentProjection>>>,
    consumer_failure: Mutex<Option<ProtocolError>>,
    #[cfg(any(test, feature = "test-support"))]
    consumer_failure_event: Mutex<Option<&'static str>>,
    consumer_transport_pending: AtomicBool,
    failed_consumer: tokio::sync::Mutex<Option<FailedConsumer>>,
    live_ready: AtomicBool,
    live_notify: Notify,
    v1_active: V1Active,
    v1_pump_tx: Mutex<Option<mpsc::UnboundedSender<V1PumpCommand>>>,
    #[cfg(test)]
    v1_dispatch_latch: Mutex<Option<receipt_owner_tests::V1DispatchLatch>>,
    #[cfg(test)]
    v1_discard_terminal_once: Mutex<Option<oneshot::Sender<(String, String)>>>,
    #[cfg(test)]
    v1_sender_probe: Mutex<Option<receipt_owner_tests::V1SenderProbe>>,
    #[cfg(test)]
    v1_detach_probes: Mutex<receipt_owner_tests::V1DetachProbes>,
    #[cfg(test)]
    v1_idle_latch: Mutex<Option<receipt_owner_tests::V1IdleLatch>>,
    #[cfg(test)]
    v1_budget_latch: Mutex<Option<receipt_owner_tests::V1BudgetLatch>>,
    #[cfg(all(test, feature = "test-local-accepted"))]
    v2_local_budget_latch: Mutex<Option<receipt_owner_tests::V1BudgetLatch>>,
    #[cfg(test)]
    v1_output_barrier_probe: Mutex<Option<receipt_owner_tests::V1OutputBarrierProbe>>,
    #[cfg(all(test, feature = "test-local-accepted"))]
    v1_local_drop_spawn: Mutex<Option<receipt_owner_tests::LocalDropSpawn>>,
    #[cfg(all(test, feature = "test-local-accepted"))]
    local_accepted_gate: Mutex<Option<receipt_owner_tests::LocalAcceptedGate>>,
    #[cfg(all(test, feature = "test-local-accepted"))]
    v1_local_finished_probe: Mutex<Option<oneshot::Sender<bool>>>,
    #[cfg(all(test, feature = "test-local-accepted"))]
    v1_local_drained_probe: Mutex<Option<(usize, oneshot::Sender<()>)>>,
    #[cfg(all(test, feature = "test-local-accepted"))]
    v1_local_end_probe: Mutex<Option<Arc<AtomicBool>>>,
    #[cfg(any(test, feature = "test-support"))]
    v1_barrier_entries: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    v2_written_window_entries: AtomicU64,
    #[cfg(feature = "test-support")]
    v2_prompt_release_pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    history_displays: Mutex<HistoryDisplays>,
    history_before_assistant: AtomicU64,
    history_turn: Mutex<Option<Arc<PaidBuffer<String>>>>,
    pump_stop: CancellationToken,
    pump_finished: AtomicBool,
    pump_done: Notify,
    config_inflight: AtomicUsize,
    history_epoch: AtomicU64,
    lifecycle_gate: Mutex<Option<Arc<tokio::sync::Mutex<()>>>>,
    handle: Arc<SessionHandle>,
    cancel: CancellationToken,
    closed: AtomicBool,
    interaction_permit: Mutex<Option<Arc<SessionPermit>>>,
    events: Mutex<Option<SessionEventReceiver>>,
    busy: AtomicBool,
    prompt_lock: tokio::sync::Mutex<()>,
    turn_cancel: Mutex<ClientTurnCancel>,
    generation: AtomicU64,
    active_generation: AtomicU64,
    links: SessionLinks,
    owner: ResourceOwner,
    replies: Mutex<HashMap<u64, PendingReply>>,
    replies_v2: Mutex<HashMap<u64, PendingV2>>,
    cancels_v2: Mutex<HashMap<u64, RequestCancellation>>,
    usage: Mutex<V1Events>,
    usage_v2: Mutex<V2Events>,
    config_delivered: Mutex<(u64, Vec<WriteTicket>)>,
    /// Revision plus the next unsent config update. A partial notify resumes here.
    config_emit_at: Mutex<(u64, u16)>,
    failed_config_tickets: Mutex<Vec<WriteTicket>>,
    /// Notifies that reached the wire before their journal append failed.
    pending_journal: Arc<crate::projection::JournalQueue>,
    protocol_v2: AtomicBool,
    pump: Mutex<Option<Arc<EventPump>>>,
    messages: AtomicU64,
    /// One foreground slot for the running turn and every prompt queued behind it.
    v2_foreground: Mutex<V2Foreground>,
    rewind_choice: Mutex<Option<RewindChoice>>,
    rewind_generation: AtomicU64,
    cancelled_rewinds: Mutex<Vec<u64>>,
    lifecycle_hold: AtomicBool,
    service: Mutex<Option<crate::session_lifecycle::ServiceLink>>,
    /// Assistant text that must be committed because v1 cannot show a notice or compaction.
    pending_fallback: Mutex<VecDeque<PendingFallback>>,
    fallback_summary: Mutex<Option<PendingSummary>>,
    pending_neutral: Mutex<HashMap<String, PendingNeutral>>,
    root_cursor: Mutex<RootSourceCursor>,
    query: Mutex<Option<context::ActiveQuery>>,
    skip_agent_journal: AtomicBool,
}

#[derive(Clone)]
struct RewindChoice {
    token: String,
    epoch: u64,
    indexes: Vec<u64>,
    generation: u64,
}

enum Intake {
    Prompt,
    Command(shell::slash_commands::SlashCommand),
    Rewind {
        index: u64,
        epoch: u64,
        candidates: Vec<u64>,
        generation: u64,
    },
    LocalText(String),
    Skill {
        name: String,
        args: String,
    },
}

struct PendingV2 {
    wire_id: String,
    send: V2PromptReply,
}

struct TurnTickets {
    tickets: Vec<WriteTicket>,
    ack: oneshot::Sender<bool>,
    terminal_failed: bool,
}

enum TurnDone {
    Finished(TurnTickets),
    /// The idle update was not written. The prompt task must not `ReleaseTurn`.
    TerminalUnsent,
}

enum TurnWaiter {
    Standard(oneshot::Sender<TurnDone>),
    QueueEcho(oneshot::Sender<TurnDone>),
}

impl TurnWaiter {
    fn into_sender(self) -> oneshot::Sender<TurnDone> {
        match self {
            Self::Standard(sender) | Self::QueueEcho(sender) => sender,
        }
    }
}

struct EventPump {
    waiters: Mutex<HashMap<String, TurnWaiter>>,
    ready: AtomicBool,
    ready_notify: Notify,
    /// Set only while the v1 pump is blocked on an empty event queue.
    idle: AtomicBool,
    idle_notify: Notify,
}

/// Registered session. Cleanup asks the shell handle to stop; it does not take
/// another history lease.
#[derive(Clone)]
pub struct SessionCell {
    inner: Arc<SessionInner>,
}

pub(crate) struct TurnGuard {
    inner: Arc<SessionInner>,
}

struct ConfigAdmission(Arc<SessionInner>);
impl Drop for ConfigAdmission {
    fn drop(&mut self) {
        self.0.config_inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.inner.busy.store(false, Ordering::SeqCst);
        self.inner.links.turns.release();
    }
}

impl SessionCell {
    #[cfg(all(test, feature = "test-local-accepted"))]
    pub(crate) fn take_local_drop_spawn(
        &self,
        wire_id: &str,
        rpc: RpcToken,
    ) -> Option<receipt_owner_tests::LocalDropSpawn> {
        let mut slot = self
            .inner
            .v1_local_drop_spawn
            .lock()
            .expect("local drop spawn");
        if slot.as_ref().is_none_or(|probe| probe.wire_id != wire_id) {
            return None;
        }
        if let Some(gate) = self
            .inner
            .local_accepted_gate
            .lock()
            .expect("local accepted gate")
            .as_mut()
        {
            gate.rpc = Some(rpc);
        }
        slot.take()
    }

    /// Live observability of the translator selected for this session's protocol.
    pub fn observability(&self) -> crate::observability::SessionObservability {
        if self.inner.protocol_v2.load(Ordering::SeqCst) {
            self.inner
                .usage_v2
                .lock()
                .expect("v2 usage")
                .usage_snapshot()
        } else {
            self.inner.usage.lock().expect("usage").usage_snapshot()
        }
    }

    pub(crate) fn active_provider(&self) -> Option<String> {
        self.inner.handle.live_route_slot().and_then(|slot| {
            let route = slot.lock().ok()?;
            if route.route_name.is_empty() {
                None
            } else {
                Some(route.route_name.clone())
            }
        })
    }

    pub(crate) fn bind_subagents(&self, projection: Arc<crate::subagents::SubagentProjection>) {
        projection.bind(&self.inner.handle);
        projection.bind_journal(Arc::clone(&self.inner.pending_journal));
        *self.inner.subagents.lock().expect("subagent projection") = Some(projection);
    }
    pub(crate) async fn cancel_child(&self, id: &str) -> AcpResult<bool> {
        let projection = self
            .inner
            .subagents
            .lock()
            .expect("subagent projection")
            .clone();
        match projection {
            Some(p) => p.cancel_declared_child(id).await,
            None => Ok(false),
        }
    }
    async fn project_child(
        &self,
        event: &SessionEvent,
        token: Option<EventWriteToken>,
        presentation: Option<&shell::EventPresentation>,
    ) -> AcpResult<Option<(Vec<WriteTicket>, bool)>> {
        let projection = self
            .inner
            .subagents
            .lock()
            .expect("subagent projection")
            .clone();
        match projection {
            Some(p) => match p.event(event, token, presentation).await {
                Ok(Some(emitted)) => {
                    p.take_pending();
                    p.retain_complete_receipt(token, event, &emitted)?;
                    let any = !emitted.is_empty();
                    Ok(Some((emitted, any)))
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            },
            None => Ok(None),
        }
    }
    fn take_child_writes(&self) -> Vec<WriteTicket> {
        self.inner
            .subagents
            .lock()
            .expect("subagent projection")
            .as_ref()
            .map(|p| p.take_pending())
            .unwrap_or_default()
    }

    pub(crate) fn owns_handle(&self, handle: &Arc<SessionHandle>) -> bool {
        Arc::ptr_eq(&self.inner.handle, handle)
    }
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn consumer_failure_event_for_test(&self) -> Option<&'static str> {
        *self
            .inner
            .consumer_failure_event
            .lock()
            .expect("consumer failure event")
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn config_retry_cursor_for_test(&self) -> (u64, u16) {
        *self
            .inner
            .config_emit_at
            .lock()
            .expect("config emit cursor")
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn holds_unwritten_config_for_test(&self, revision: u64) -> bool {
        let failed = self.inner.failed_consumer.lock().await;
        let Some((receiver, _, Some(held))) = failed.as_ref() else {
            return false;
        };
        held.iter().any(|packet| {
            matches!(&packet.event,
            SessionEvent::ConfigCommitted { config } if config.revision == revision)
                && packet.token.is_some()
                && receiver.processing_workspace(packet.token).is_some()
        })
    }

    /// Test witness for the actual failed event and its still-owned source token.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn holds_unwritten_text_for_test(&self, text: &str) -> bool {
        fn matches_text(event: &SessionEvent, text: &str) -> bool {
            match event {
                SessionEvent::TextDelta { text: actual } => actual == text,
                SessionEvent::SubagentTranscript { event, .. } => matches_text(event, text),
                _ => false,
            }
        }
        let failed = self.inner.failed_consumer.lock().await;
        let Some((receiver, _, Some(held))) = failed.as_ref() else {
            return false;
        };
        held.iter().any(|packet| {
            matches_text(&packet.event, text)
                && packet.token.is_some()
                && receiver.processing_source(packet.token).is_some()
                && receiver.processing_workspace(packet.token).is_some()
        })
    }

    /// Actual v2 translator storage, including its paid terminal replay cache.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn v2_projection_retained_bytes_for_test(&self) -> usize {
        self.inner
            .usage_v2
            .lock()
            .expect("v2 usage")
            .retained_bytes()
    }

    /// Number of actual v1 output barriers entered by the active consumer.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn v1_barrier_entries_for_test(&self) -> u64 {
        self.inner.v1_barrier_entries.load(Ordering::SeqCst)
    }

    /// Number of live root windows that entered the v2 output barrier.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn v2_written_window_entries_for_test(&self) -> u64 {
        self.inner.v2_written_window_entries.load(Ordering::SeqCst)
    }

    /// Pause the next prompt's written window before its source tokens are retired.
    /// Dropping the returned sender also releases the consumer.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn pause_v2_prompt_release_for_test(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, reached) = oneshot::channel();
        let (resume, released) = oneshot::channel();
        let mut slot = self
            .inner
            .v2_prompt_release_pause
            .lock()
            .expect("prompt pause");
        assert!(slot.is_none());
        *slot = Some((entered, released));
        (reached, resume)
    }

    pub fn consumer_failure(&self) -> Option<ProtocolError> {
        self.inner
            .consumer_failure
            .lock()
            .expect("consumer failure")
            .clone()
    }
    pub(crate) fn finish_consumer_connection_cleanup(&self) {
        if self
            .inner
            .consumer_transport_pending
            .swap(false, Ordering::SeqCst)
        {
            (self.inner.links.close_connection)();
        }
    }
    pub fn consumer_connection_cleanup_pending(&self) -> bool {
        self.inner.consumer_transport_pending.load(Ordering::SeqCst)
    }
    pub fn consumer_shutdown_requested(&self) -> bool {
        self.inner.pump_stop.is_cancelled()
    }
    pub(crate) fn activate_live(&self) {
        if self.inner.closed.load(Ordering::SeqCst) {
            return;
        }
        self.inner.live_ready.store(true, Ordering::SeqCst);
        self.inner.live_notify.notify_waiters();
    }

    /// Flush events already queued at session start before the caller can pause the writer.
    /// A later ordinary update must still be able to fail admission on its own.
    pub(crate) async fn wait_consumer_idle(&self) {
        if self.inner.protocol_v2.load(Ordering::SeqCst) {
            return;
        }
        self.activate_live();
        let Some(pump) = self.inner.pump.lock().expect("event pump").clone() else {
            return;
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let notified = pump.idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if pump.idle.load(Ordering::SeqCst) {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }
    pub(crate) async fn initialize_consumer(&self, flavor: crate::ProtocolFlavor) -> AcpResult<()> {
        self.inner
            .protocol_v2
            .store(flavor == crate::ProtocolFlavor::V2, Ordering::SeqCst);
        if flavor == crate::ProtocolFlavor::V1 {
            self.ensure_v1_pump().await
        } else {
            self.ensure_pump().await;
            Ok(())
        }
    }
    pub(crate) fn bind_interaction_permit(&self, permit: Arc<SessionPermit>) {
        *self
            .inner
            .interaction_permit
            .lock()
            .expect("interaction permit") = Some(permit);
    }

    pub(crate) fn client_permit(&self) -> Option<Arc<SessionPermit>> {
        self.inner
            .interaction_permit
            .lock()
            .expect("interaction permit")
            .clone()
    }

    pub(crate) fn bind_lifecycle_gate(&self, gate: Arc<tokio::sync::Mutex<()>>) {
        *self.inner.lifecycle_gate.lock().expect("lifecycle gate") = Some(gate);
    }

    pub(crate) fn bind_service(&self, link: crate::session_lifecycle::ServiceLink) {
        *self.inner.service.lock().expect("service") = Some(link);
    }

    pub(crate) fn set_history_epoch(&self, epoch: u64) {
        self.inner.history_epoch.store(epoch, Ordering::SeqCst);
    }

    pub(crate) async fn initialize_history(&self) -> AcpResult<()> {
        self.set_history_epoch(
            self.inner
                .handle
                .history_epoch()
                .await
                .map_err(ProtocolError::internal)?,
        );
        let sequence = self
            .inner
            .handle
            .client_message_sequence()
            .await
            .map_err(ProtocolError::internal)?;
        self.inner.generation.store(sequence, Ordering::SeqCst);
        self.inner.messages.store(sequence, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn enter_mutation(&self) -> AcpResult<Option<tokio::sync::OwnedMutexGuard<()>>> {
        if let Ok(service) = self.receipt_service() {
            service.settle_written_receipts(&self.native_id());
        }
        self.inner
            .lifecycle_gate
            .lock()
            .expect("lifecycle gate")
            .clone()
            .map(|gate| {
                gate.try_lock_owned().map_err(|_| {
                    ProtocolError::invalid_request("session lifecycle operation in progress")
                })
            })
            .transpose()
    }
    pub(crate) async fn fork_history(
        &self,
        transactions: chat::SessionTransactions,
        target: chat::SessionDescriptor,
    ) -> AcpResult<chat::ForkedSession> {
        if self.is_busy() {
            return Err(ProtocolError::invalid_request(
                "session has an active operation",
            ));
        }
        self.inner
            .handle
            .fork_history(transactions, target)
            .await
            .map_err(ProtocolError::internal)
    }

    pub(crate) fn native_id(&self) -> String {
        self.inner.handle.session_id()
    }
    pub(crate) async fn prepare_delete(&self) -> AcpResult<chat::DeleteGuard> {
        close_interaction_permit(&self.inner);
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner
            .handle
            .prepare_delete()
            .await
            .map_err(ProtocolError::internal)
    }

    pub fn is_busy(&self) -> bool {
        self.inner.busy.load(Ordering::SeqCst)
            || self.inner.config_inflight.load(Ordering::SeqCst) > 0
            || self
                .inner
                .v2_foreground
                .lock()
                .expect("foreground")
                .inflight
                > 0
    }

    pub(crate) async fn seal_transport_ended(&self) -> AcpResult<()> {
        close_interaction_permit(&self.inner);
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        self.inner
            .turn_cancel
            .lock()
            .expect("turn cancel")
            .cancel_silent();
        self.confirm_tree_shutdown()
            .await
            .map_err(CloseWaitError::into_protocol)?;
        self.stop_event_pump().await;
        self.settle_terminated_children().await
    }

    async fn stop_event_pump(&self) {
        self.inner.pump_stop.cancel();
        if self.inner.pump.lock().expect("event pump").is_some() {
            loop {
                let done = self.inner.pump_done.notified();
                tokio::pin!(done);
                done.as_mut().enable();
                if self.inner.pump_finished.load(Ordering::SeqCst) {
                    break;
                }
                done.await;
            }
        }
    }

    /// Called only after actual actor and consumer exit. Transport termination
    /// settles child waiters even if journal persistence still needs a retry.
    async fn settle_terminated_children(&self) -> AcpResult<()> {
        if self.inner.links.outbox.control().termination().is_none() {
            return Ok(());
        }
        let projection = self
            .inner
            .subagents
            .lock()
            .expect("subagent projection")
            .clone();
        if let Some(projection) = projection {
            projection.settle_receipts(true).await?;
        }
        let mut failed = self.inner.failed_consumer.lock().await;
        if let Some((rx, _, held)) = failed.as_mut() {
            if let Some(held) = held {
                for mut item in held.drain(..) {
                    confirm_packet_terminal_writes(&mut item, false);
                    confirm_child_write(item.event, false);
                }
            }
            while let Ok(event) = rx.try_recv() {
                confirm_child_write(event, false);
            }
        }
        failed.take();
        self.inner
            .consumer_transport_pending
            .store(false, Ordering::SeqCst);
        Ok(())
    }

    pub async fn close(&self) -> AcpResult<crate::CleanupReport> {
        self.close_for_resource()
            .await
            .map_err(CloseWaitError::into_protocol)
    }

    async fn close_for_resource(&self) -> Result<crate::CleanupReport, CloseWaitError> {
        self.clear_rewind_choice();
        close_interaction_permit(&self.inner);
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        self.inner
            .turn_cancel
            .lock()
            .expect("turn cancel")
            .cancel_silent();
        let (generation, start) = {
            let mut state = self.inner.close_state.lock().expect("close state");
            if let Some((_, Ok(report))) = &state.result {
                return Ok(report.clone());
            }
            if state.running {
                (state.generation, false)
            } else {
                state.generation = state.generation.saturating_add(1);
                state.running = true;
                state.result = None;
                (state.generation, true)
            }
        };
        if start {
            let cell = self.clone();
            tokio::spawn(async move {
                use futures::FutureExt;
                // The task, not a particular caller, owns the whole cleanup.
                // The hard deadline bounds it even if every soft waiter drops.
                let operation =
                    std::panic::AssertUnwindSafe(cell.close_until_stopped()).catch_unwind();
                let result =
                    match tokio::time::timeout(cell.inner.links.limits.cleanup_hard, operation)
                        .await
                    {
                        Ok(Ok(result)) => result,
                        Ok(Err(_)) => Err(CloseWaitError::Other(ProtocolError::internal(
                            "session cleanup task failed; retry close",
                        ))),
                        Err(_) => Err(CloseWaitError::Other(ProtocolError::internal(
                            "session shutdown not confirmed; retry close",
                        ))),
                    };
                let mut state = cell.inner.close_state.lock().expect("close state");
                if state.generation == generation {
                    state.running = false;
                    state.result = Some((generation, result));
                }
                drop(state);
                cell.inner.close_changed.notify_waiters();
            });
        }
        let wait = async {
            loop {
                let changed = self.inner.close_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let state = self.inner.close_state.lock().expect("close state");
                    if let Some((completed, result)) = &state.result {
                        if *completed == generation {
                            return result.clone();
                        }
                    }
                    if state.generation != generation {
                        return Err(CloseWaitError::Other(ProtocolError::internal(
                            "session cleanup retry in progress",
                        )));
                    }
                }
                changed.await;
            }
        };
        let deadline = self
            .inner
            .links
            .limits
            .cleanup_soft
            .min(self.inner.links.limits.cleanup_hard);
        tokio::time::timeout(deadline, wait).await.map_err(|_| {
            CloseWaitError::Unconfirmed(ProtocolError::internal(
                "session shutdown not confirmed; retry close",
            ))
        })?
    }

    async fn confirm_tree_shutdown(&self) -> Result<(), CloseWaitError> {
        // Keep the descendants-first fence. The subsequent full-tree pass can
        // still report incomplete root tasks or newly admitted descendants.
        self.inner
            .handle
            .shutdown_subagents()
            .await
            .map_err(|error| CloseWaitError::Other(ProtocolError::internal(error.to_string())))?;
        let report = self
            .inner
            .handle
            .shutdown_tree_with_report()
            .await
            .map_err(|error| CloseWaitError::Other(ProtocolError::internal(error)))?;
        if report.is_clean() {
            return Ok(());
        }
        // Resource cleanup only carries the message. Preserve the shell's
        // failure detail there even when the ACP caller also gets the report.
        let message = match report.errors.as_slice() {
            [] => "session tree shutdown unconfirmed; retry close".to_owned(),
            [(_, error)] if report.unconfirmed_agent_paths.len() <= 1 => error.clone(),
            errors => errors
                .iter()
                .map(|(path, error)| format!("{path}: {error}"))
                .collect::<Vec<_>>()
                .join("; "),
        };
        let error = ProtocolError::internal(message).with_data(serde_json::json!({
            "cleanupUnconfirmedTaskIds": report.cleanup_unconfirmed_task_ids,
            "unconfirmedAgentPaths": report.unconfirmed_agent_paths,
            "timedOut": report.timed_out,
            "errors": report.errors,
        }));
        if report.errors.is_empty() {
            Err(CloseWaitError::Unconfirmed(error))
        } else {
            Err(CloseWaitError::Other(error))
        }
    }

    async fn close_until_stopped(&self) -> Result<crate::CleanupReport, CloseWaitError> {
        self.confirm_tree_shutdown().await?;
        self.finish_close().await.map_err(CloseWaitError::Other)
    }

    async fn finish_close(&self) -> AcpResult<crate::CleanupReport> {
        // The pump retains the actual receiver and write tickets while a
        // physical write is unconfirmed. Bound this wait without aborting the
        // pump or releasing its owners; a later close may observe its receipt.
        if tokio::time::timeout(self.inner.links.limits.cleanup_hard, self.stop_event_pump())
            .await
            .is_err()
        {
            return Err(ProtocolError::internal(
                "event consumer write shutdown not confirmed; retry close",
            ));
        }
        self.settle_terminated_children().await?;
        if !flush_pending_journal(&self.inner) {
            return Err(ProtocolError::internal(
                "history projection append not confirmed; retry close",
            ));
        }
        // An errored write barrier is not a receipt. Preserve the receiver and
        // its source guards until either the write succeeds or the actual
        // transport terminates after the actor and pump have stopped.
        let mut terminated_during_drain = false;
        {
            let mut failed = self.inner.failed_consumer.lock().await;
            if self.inner.links.outbox.control().termination().is_some() {
                terminated_during_drain = true;
            } else if let Some((rx, tickets, held)) = failed.as_mut() {
                // Even when the failing prefix retained no packet, the
                // receiver can contain later events that were already admitted.
                // Keep the exact queue with the failed consumer across retries.
                let held = held.get_or_insert_with(VecDeque::new);
                while let Ok(event) = rx.try_recv() {
                    held.push_back(DequeuedEvent::from_receiver(event, rx));
                }
                admit_held_batch(self, &self.inner, rx, tickets, held).await;
                if !held.is_empty() {
                    if self.inner.links.outbox.control().termination().is_some() {
                        terminated_during_drain = true;
                    } else {
                        return Err(ProtocolError::internal(
                            "event consumer write shutdown not confirmed; retry close",
                        ));
                    }
                }
                if !terminated_during_drain {
                    if self.inner.links.outbox.barrier(tickets).await.is_err() {
                        if self.inner.links.outbox.control().termination().is_some() {
                            terminated_during_drain = true;
                        } else {
                            return Err(ProtocolError::internal(
                                "event consumer write shutdown not confirmed; retry close",
                            ));
                        }
                    } else {
                        if !flush_pending_journal(&self.inner) {
                            return Err(ProtocolError::internal(
                                "history projection append not confirmed; retry close",
                            ));
                        }
                        failed.take();
                        // A normal shutdown can park returned envelopes without
                        // a consumer fault. Once their real write barriers have
                        // completed, they no longer require transport teardown.
                        // A faulted consumer still closes the connection after
                        // the close response, preserving its existing contract.
                        if self
                            .inner
                            .consumer_failure
                            .lock()
                            .expect("consumer failure")
                            .is_none()
                        {
                            self.inner
                                .consumer_transport_pending
                                .store(false, Ordering::SeqCst);
                        }
                    }
                }
            }
        }
        // This must run outside failed_consumer's mutex: it confirms every
        // retained child receipt as Discarded, then releases the exact owners.
        if terminated_during_drain {
            self.settle_terminated_children().await?;
        }
        if !flush_pending_journal(&self.inner) {
            return Err(ProtocolError::internal(
                "history projection append not confirmed; retry close",
            ));
        }
        self.inner
            .handle
            .shutdown_history()
            .await
            .map_err(ProtocolError::internal)?;
        let projection = self
            .inner
            .subagents
            .lock()
            .expect("subagent projection")
            .clone();
        if let Some(projection) = projection {
            projection
                .settle_receipts(self.inner.links.outbox.control().termination().is_some())
                .await?;
            projection.finish_replay().await?;
            projection.retire().await;
        }
        *self
            .inner
            .history_displays
            .lock()
            .expect("history displays") = (None, None);
        self.inner.history_turn.lock().expect("history turn").take();
        *self.inner.root_cursor.lock().expect("root source cursor") = RootSourceCursor::default();
        *self.inner.usage.lock().expect("usage") = V1Events::default();
        *self.inner.usage_v2.lock().expect("v2 usage") = V2Events::default();
        Ok(crate::CleanupReport {
            confirmed: 1,
            ..Default::default()
        })
    }

    pub(crate) async fn replay(
        &self,
        flavor: crate::ProtocolFlavor,
    ) -> AcpResult<crate::ReplayTicket> {
        if self.is_busy() {
            return Err(ProtocolError::invalid_request(
                "session has an active prompt",
            ));
        }
        if !flush_pending_journal(&self.inner) {
            return Err(ProtocolError::internal(
                "history projection append not confirmed; retry close",
            ));
        }
        let (snapshot_guard, projection_cap) = crate::history::HistoryProjector::reserve_snapshot(
            &self.inner.handle,
            &self.inner.links.content_budget,
        )
        .await?;
        let (updates, mut content) = crate::history::HistoryProjector::project(
            &self.inner.handle,
            flavor,
            &self.inner.links.content_budget,
            projection_cap,
        )
        .await?;
        content.push(snapshot_guard);
        let caps = client_observability(&self.inner);
        let updates: Vec<_> = updates
            .into_iter()
            .filter(|update| {
                if crate::observability::is_compaction_update(update) && !caps.compaction {
                    return false;
                }
                if crate::observability::is_notice_update(update) && !caps.notices {
                    return false;
                }
                true
            })
            .collect();
        let update_count = updates.len();
        let mut replay = crate::ReplayTicket {
            update_count,
            outbox: self.inner.links.outbox.clone(),
            tickets: Vec::new(),
            content: Some(content),
        };
        let projection = self
            .inner
            .subagents
            .lock()
            .expect("subagent projection")
            .clone();
        let root_tool_ids = projection
            .as_ref()
            .map(|p| p.root_tool_ids(&updates))
            .transpose()?
            .unwrap_or_default();
        let send_root = async {
            for update in updates {
                match (self.inner.links.notify)(
                    "session/update",
                    serde_json::json!({"sessionId":self.inner.handle.session_id(),"update":update}),
                ) {
                    Ok(ticket) => replay.tickets.push(ticket),
                    Err(error) => return Err(error),
                }
                if replay.tickets.len() >= 16 {
                    self.inner.links.outbox.barrier(&replay.tickets).await?;
                    replay.tickets.clear();
                }
            }
            Ok(())
        };
        if let Some(projection) = projection {
            let child_updates = projection.replay(&root_tool_ids, send_root).await?;
            replay.update_count += child_updates;
        } else {
            send_root.await?;
        }
        Ok(replay)
    }

    pub(crate) async fn config_view(&self) -> AcpResult<crate::ConfigView> {
        let snapshot = self
            .inner
            .handle
            .config_snapshot()
            .await
            .map_err(ProtocolError::internal)?;
        Ok(crate::ConfigView::from_runtime(
            &snapshot,
            crate::ConfigCapabilities::default(),
        ))
    }

    pub(crate) async fn set_legacy_model(
        &self,
        model_id: &str,
        cancellation: RequestCancellation,
    ) -> AcpResult<crate::ConfigView> {
        let shell::SessionConfigChange::Route { provider, model } =
            crate::legacy_model_change(model_id)?
        else {
            unreachable!()
        };
        let value = serde_json::to_string(&(provider, model))
            .map_err(|_| ProtocolError::internal("legacy model encoding failed"))?;
        self.set_config("model", &value, cancellation, crate::ProtocolFlavor::V1)
            .await
    }

    pub(crate) async fn set_config(
        &self,
        id: &str,
        value: &str,
        cancellation: RequestCancellation,
        flavor: crate::ProtocolFlavor,
    ) -> AcpResult<crate::ConfigView> {
        let mutation = self.enter_mutation()?;
        self.inner.config_inflight.fetch_add(1, Ordering::SeqCst);
        let _admission = ConfigAdmission(Arc::clone(&self.inner));
        drop(mutation);
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(ProtocolError::invalid_request("session is closed"));
        }
        let change = crate::ConfigView::change(id, value)?;
        let cancel = CancellationToken::new();
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => { cancel.cancel(); return Err(ProtocolError::new(ProtocolError::REQUEST_CANCELLED, "cancelled")); }
            result = self.inner.handle.submit_config(change, cancel.clone()) => result,
        };
        let (snapshot, committed_error) = match result {
            Ok(snapshot) => (snapshot, None),
            Err(error) if error == shell::CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED => {
                // This exact core outcome means rename committed. Ordinary
                // failures must not be reinterpreted as successful mutations.
                let snapshot = self
                    .inner
                    .handle
                    .config_snapshot()
                    .await
                    .map_err(ProtocolError::internal)?;
                (snapshot, Some(error))
            }
            Err(error) => return Err(ProtocolError::invalid_params(error)),
        };
        if snapshot.active_turn.is_none() {
            let tickets = match emit_config_once(&self.inner, &snapshot, flavor) {
                Ok(tickets) => tickets,
                Err(error) => {
                    consumer_fault(&self.inner, error.clone());
                    let partial = std::mem::take(
                        &mut *self
                            .inner
                            .failed_config_tickets
                            .lock()
                            .expect("failed config tickets"),
                    );
                    if let Err(flush_error) = self.inner.links.outbox.barrier(&partial).await {
                        consumer_fault(&self.inner, flush_error);
                    }
                    (self.inner.links.close_connection)();
                    return Err(error);
                }
            };
            if let Err(error) = self.inner.links.outbox.barrier(&tickets).await {
                self.inner.cancel.cancel();
                (self.inner.links.close_connection)();
                return Err(error);
            }
        }
        if let Some(error) = committed_error {
            return Err(ProtocolError::internal(error));
        }
        Ok(crate::ConfigView::from_runtime(
            &snapshot,
            crate::ConfigCapabilities::default(),
        ))
    }

    pub(crate) fn new(
        handle: Arc<SessionHandle>,
        cancel: CancellationToken,
        links: SessionLinks,
    ) -> Self {
        let owner = ResourceOwner::new(links.connection, handle.session_id());
        let pending_journal = Arc::new(crate::projection::JournalQueue::new(
            links.content_budget.clone(),
        ));
        let mut usage = V1Events::default();
        usage.bind_processing(handle.processing_admission());
        let usage_v2 = V2Events::default();

        Self {
            inner: Arc::new(SessionInner {
                close_state: Mutex::new(CloseState::default()),
                close_changed: Notify::new(),
                subagents: Mutex::new(None),
                consumer_failure: Mutex::new(None),
                #[cfg(any(test, feature = "test-support"))]
                consumer_failure_event: Mutex::new(None),
                consumer_transport_pending: AtomicBool::new(false),
                failed_consumer: tokio::sync::Mutex::new(None),
                live_ready: AtomicBool::new(false),
                live_notify: Notify::new(),
                v1_active: V1Active::default(),
                v1_pump_tx: Mutex::new(None),
                #[cfg(test)]
                v1_dispatch_latch: Mutex::new(None),
                #[cfg(test)]
                v1_discard_terminal_once: Mutex::new(None),
                #[cfg(test)]
                v1_sender_probe: Mutex::new(None),
                #[cfg(test)]
                v1_detach_probes: Mutex::new(receipt_owner_tests::V1DetachProbes::default()),
                #[cfg(test)]
                v1_idle_latch: Mutex::new(None),
                #[cfg(test)]
                v1_budget_latch: Mutex::new(None),
                #[cfg(all(test, feature = "test-local-accepted"))]
                v2_local_budget_latch: Mutex::new(None),
                #[cfg(test)]
                v1_output_barrier_probe: Mutex::new(None),
                #[cfg(all(test, feature = "test-local-accepted"))]
                v1_local_drop_spawn: Mutex::new(None),
                #[cfg(all(test, feature = "test-local-accepted"))]
                local_accepted_gate: Mutex::new(None),
                #[cfg(all(test, feature = "test-local-accepted"))]
                v1_local_finished_probe: Mutex::new(None),
                #[cfg(all(test, feature = "test-local-accepted"))]
                v1_local_drained_probe: Mutex::new(None),
                #[cfg(all(test, feature = "test-local-accepted"))]
                v1_local_end_probe: Mutex::new(None),
                #[cfg(any(test, feature = "test-support"))]
                v1_barrier_entries: AtomicU64::new(0),
                #[cfg(any(test, feature = "test-support"))]
                v2_written_window_entries: AtomicU64::new(0),
                #[cfg(feature = "test-support")]
                v2_prompt_release_pause: Mutex::new(None),
                history_displays: Mutex::new((None, None)),
                history_before_assistant: AtomicU64::new(0),
                history_turn: Mutex::new(None),
                pump_stop: CancellationToken::new(),
                pump_finished: AtomicBool::new(false),
                pump_done: Notify::new(),
                config_inflight: AtomicUsize::new(0),
                history_epoch: AtomicU64::new(0),
                lifecycle_gate: Mutex::new(None),
                handle,
                cancel,
                closed: AtomicBool::new(false),
                interaction_permit: Mutex::new(None),
                events: Mutex::new(None),
                busy: AtomicBool::new(false),
                prompt_lock: tokio::sync::Mutex::new(()),
                turn_cancel: Mutex::new(ClientTurnCancel::default()),
                generation: AtomicU64::new(0),
                active_generation: AtomicU64::new(0),
                links,
                owner,
                replies: Mutex::new(HashMap::new()),
                replies_v2: Mutex::new(HashMap::new()),
                cancels_v2: Mutex::new(HashMap::new()),
                usage: Mutex::new(usage),
                usage_v2: Mutex::new(usage_v2),
                config_delivered: Mutex::new((0, Vec::new())),
                config_emit_at: Mutex::new((0, 0)),
                failed_config_tickets: Mutex::new(Vec::new()),
                pending_journal,
                protocol_v2: AtomicBool::new(false),
                pump: Mutex::new(None),
                messages: AtomicU64::new(0),
                v2_foreground: Mutex::new(V2Foreground::default()),
                rewind_choice: Mutex::new(None),
                rewind_generation: AtomicU64::new(0),
                cancelled_rewinds: Mutex::new(Vec::new()),
                lifecycle_hold: AtomicBool::new(false),
                service: Mutex::new(None),
                pending_fallback: Mutex::new(VecDeque::new()),
                fallback_summary: Mutex::new(None),
                pending_neutral: Mutex::new(HashMap::new()),
                root_cursor: Mutex::new(RootSourceCursor::default()),
                query: Mutex::new(None),
                skip_agent_journal: AtomicBool::new(false),
            }),
        }
    }

    /// Claim this session and one foreground slot. A second caller is rejected
    /// without waiting for [`Self::prompt_lock`].
    pub(crate) fn try_begin(&self) -> AcpResult<TurnGuard> {
        let _mutation = self.enter_mutation()?;
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(ProtocolError::invalid_request("session is closed"));
        }
        if self.inner.busy.swap(true, Ordering::SeqCst) {
            return Err(ProtocolError::invalid_request(
                "session already has an active prompt",
            ));
        }
        if !self.inner.links.turns.try_acquire() {
            self.inner.busy.store(false, Ordering::SeqCst);
            return Err(ProtocolError::invalid_request("foreground turn limit"));
        }
        *self.inner.turn_cancel.lock().expect("turn cancel") = ClientTurnCancel::default();
        let generation = self.inner.generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.inner
            .active_generation
            .store(generation, Ordering::SeqCst);
        Ok(TurnGuard {
            inner: Arc::clone(&self.inner),
        })
    }

    pub(crate) fn arm_reply(&self, rpc: RpcToken, wire_id: String, reply: PromptReply) {
        self.inner.replies.lock().expect("replies").insert(
            rpc.raw(),
            PendingReply {
                wire_id,
                send: reply,
            },
        );
    }

    fn receipt_service(&self) -> AcpResult<crate::SessionLifecycleService> {
        self.inner
            .service
            .lock()
            .expect("service")
            .as_ref()
            .and_then(|link| link.upgrade())
            .ok_or_else(|| ProtocolError::internal("session receipt owner unavailable"))
    }

    pub(crate) fn fail_reply(&self, rpc: RpcToken, error: ProtocolError) {
        if self
            .inner
            .replies
            .lock()
            .expect("replies")
            .contains_key(&rpc.raw())
        {
            let _ = self.submit_reply(rpc, Err(error), Vec::new(), true);
        }
    }

    pub(crate) fn arm_v2(
        &self,
        rpc: RpcToken,
        wire_id: String,
        cancel: RequestCancellation,
        reply: impl FnOnce(
                Result<v2::PromptResponse, ProtocolError>,
            ) -> Result<(), agent_client_protocol::Error>
            + Send
            + 'static,
    ) {
        self.inner
            .cancels_v2
            .lock()
            .expect("v2 cancels")
            .insert(rpc.raw(), cancel);
        self.inner.replies_v2.lock().expect("v2 replies").insert(
            rpc.raw(),
            PendingV2 {
                wire_id,
                send: Box::new(reply),
            },
        );
    }

    pub(crate) fn fail_v2(&self, rpc: RpcToken, error: ProtocolError) {
        let _ = self.reply_v2(rpc, Err(error));
    }

    fn normalizer(&self, message_id: String) -> ContentNormalizer {
        ContentNormalizer::new(
            self.inner.links.limits,
            Arc::clone(&self.inner.links.content_budget),
            self.inner.handle.image_store(),
            message_id,
        )
    }
    fn input_capabilities(&self) -> InputCapabilities {
        let slot = self.inner.handle.live_route_slot();
        let route = slot
            .as_ref()
            .map(|slot| slot.lock().expect("live route").clone());
        InputCapabilities::for_route(route.as_ref())
    }

    /// Run one standard v1 prompt. Holds [`TurnLease`] until the notifications
    /// are flushed, the final response is written, and `ReleaseTurn` runs.
    pub(crate) async fn prompt_v1(
        &self,
        request: crate::content::RawV1PromptRequest,
        rpc: RpcToken,
    ) -> AcpResult<()> {
        // `cancel_current` must not take this lock.
        let _prompt = self.inner.prompt_lock.lock().await;
        let generation = self.inner.active_generation.load(Ordering::SeqCst);
        let prompt_id = format!("p-{generation}");
        let client_cancel = self.inner.turn_cancel.lock().expect("turn cancel").clone();
        let turn_cancel = client_cancel.token();
        let intake = if self.inner.handle.skills_dirty()
            && Self::matches_unknown_skill_slash(&request.prompt)
        {
            let fresh = tokio::select! {
                biased;
                _ = turn_cancel.cancelled() => {
                    return self
                        .finish(
                            rpc,
                            Ok(v1::PromptResponse::new(v1::StopReason::Cancelled)),
                            None,
                            Vec::new(),
                        )
                        .await;
                }
                res = self.inner.handle.preview_fresh_skills(&turn_cancel) => {
                    match res {
                        Ok(list) => list,
                        Err(_) if turn_cancel.is_cancelled() => {
                            return self
                                .finish(
                                    rpc,
                                    Ok(v1::PromptResponse::new(v1::StopReason::Cancelled)),
                                    None,
                                    Vec::new(),
                                )
                                .await;
                        }
                        Err(err) => return Err(ProtocolError::internal(err)),
                    }
                }
            };
            self.intake_with_skills(&request.prompt, Some(&fresh))
        } else {
            self.intake(&request.prompt)
        };
        if intake.is_context() {
            return self
                .drive_local_v1(
                    rpc,
                    prompt_id,
                    LocalInput::Query(request.prompt),
                    intake,
                    turn_cancel,
                )
                .await;
        }
        let store = ClientContentStore::open(self.inner.handle.session_path().as_path())
            .map_err(|_| ProtocolError::internal("client content store unavailable"))?;
        let prepared = self
            .normalizer(prompt_id.clone())
            .prepare(
                request
                    .prompt
                    .into_iter()
                    .map(WireContent::Unknown)
                    .collect(),
                &self.input_capabilities(),
                &store,
                turn_cancel.clone(),
            )
            .await;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) if error.code == ProtocolError::REQUEST_CANCELLED => {
                return self
                    .finish(
                        rpc,
                        Ok(v1::PromptResponse::new(v1::StopReason::Cancelled)),
                        None,
                        Vec::new(),
                    )
                    .await;
            }
            Err(error) => return Err(error),
        };
        if !matches!(intake, Intake::Prompt | Intake::Skill { .. }) {
            return self
                .drive_local_v1(
                    rpc,
                    prompt_id,
                    LocalInput::Client(Box::new(prepared)),
                    intake,
                    turn_cancel,
                )
                .await;
        }
        let mut events = EventHold::take(&self.inner)?;
        let client_submission = prepared.client_submission.with_turn_cancel(client_cancel);
        let (accepted_rx, outcome_rx) = if let Intake::Skill { name, args } = intake {
            self.inner
                .handle
                .submit_skill_client(
                    prompt_id.clone(),
                    name,
                    args,
                    prepared.text,
                    client_submission,
                )
                .map_err(ProtocolError::internal)?
        } else {
            self.inner
                .handle
                .prompt_client_with_images(
                    prompt_id.clone(),
                    prepared.text,
                    prepared.images,
                    client_submission,
                )
                .map_err(ProtocolError::internal)?
        };
        let handle = Arc::clone(&self.inner.handle);
        let release_id = prompt_id.clone();
        let lease = TurnLease::hold(
            self.inner.owner.clone(),
            prompt_id.clone(),
            generation,
            move || {
                handle.send(SessionCommand::ReleaseTurn {
                    prompt_id: release_id,
                });
            },
        );
        self.receipt_service()?.retain_receipt(
            rpc,
            &self.inner.handle.session_id(),
            crate::session_lifecycle::ReceiptOwner::lease(lease),
        );
        self.drive_turn(
            rpc,
            &prompt_id,
            turn_cancel,
            accepted_rx,
            outcome_rx,
            &mut events,
        )
        .await
    }

    /// Accept a v2 prompt as soon as the user message is inserted. The receipt
    /// is the live message id. Idle, not this response, ends the turn.
    pub(crate) async fn prompt_v2(
        &self,
        request: crate::content::RawV2PromptRequest,
        rpc: RpcToken,
        batch: Option<agent_client_protocol::ResponseBatchId>,
    ) -> AcpResult<()> {
        // Queued prompts share the session's one slot. A new slot is taken only
        // when this prompt is the one that will run.
        let share = self.share_foreground_for_response(rpc)?;
        let client_cancel = self.inner.turn_cancel.lock().expect("turn cancel").clone();
        let turn_cancel = client_cancel.token();
        self.receipt_service()?.bind_receipt_batch(share.rpc, batch);
        if self.v2_cancelled(rpc) {
            self.reply_v2(rpc, Err(cancelled_error()))?;
            share.finish();
            return Ok(());
        }
        self.ensure_pump().await;
        if self.v2_cancelled(rpc) {
            self.reply_v2(rpc, Err(cancelled_error()))?;
            share.finish();
            return Ok(());
        }
        let generation = self.inner.messages.fetch_add(1, Ordering::Relaxed) + 1;
        let message_id = format!("u{generation}");
        let intake = if self.inner.handle.skills_dirty()
            && Self::matches_unknown_skill_slash(&request.prompt)
        {
            let preview_cancel = self.inner.cancel.child_token();
            let fresh = tokio::select! {
                biased;
                _ = self.v2_cancel_wait(rpc) => {
                    preview_cancel.cancel();
                    self.reply_v2(rpc, Err(cancelled_error()))?;
                    share.finish();
                    return Ok(());
                }
                _ = turn_cancel.cancelled() => {
                    preview_cancel.cancel();
                    self.reply_v2(rpc, Err(cancelled_error()))?;
                    share.finish();
                    return Ok(());
                }
                res = self.inner.handle.preview_fresh_skills(&preview_cancel) => {
                    match res {
                        Ok(list) => list,
                        Err(_) if self.v2_cancelled(rpc) || turn_cancel.is_cancelled() => {
                            self.reply_v2(rpc, Err(cancelled_error()))?;
                            share.finish();
                            return Ok(());
                        }
                        Err(err) => return Err(ProtocolError::internal(err)),
                    }
                }
            };
            self.intake_with_skills(&request.prompt, Some(&fresh))
        } else {
            self.intake(&request.prompt)
        };
        if intake.is_context() {
            return self
                .drive_local_v2(
                    rpc,
                    share,
                    message_id,
                    LocalInput::Query(request.prompt),
                    intake,
                    turn_cancel,
                )
                .await;
        }
        let store = ClientContentStore::open(self.inner.handle.session_path().as_path())
            .map_err(|_| ProtocolError::internal("client content store unavailable"))?;
        let prepare_cancel = self.inner.cancel.child_token();
        let normalizer = self.normalizer(message_id.clone());
        let capabilities = self.input_capabilities();
        let preparation = normalizer.prepare(
            request
                .prompt
                .into_iter()
                .map(WireContent::Unknown)
                .collect(),
            &capabilities,
            &store,
            prepare_cancel.clone(),
        );
        tokio::pin!(preparation);
        let prepared = tokio::select! {
            biased;
            _ = self.v2_cancel_wait(rpc) => {
                prepare_cancel.cancel();
                return match preparation.await {
                    Ok(prepared) => match prepared.client_submission.reject() {
                        PromptInsertError::NotInserted => Err(cancelled_error()),
                        rejection => Err(ProtocolError::internal(rejection.to_string())),
                    },
                    Err(error) => Err(error),
                };
            }
            result = &mut preparation => result?,
        };
        if self.v2_cancelled(rpc) {
            let rejection = prepared.client_submission.reject();
            if rejection == PromptInsertError::NotInsertedCleanupUnconfirmed {
                return Err(ProtocolError::internal(rejection.to_string()));
            }
            return Err(cancelled_error());
        }
        if !matches!(intake, Intake::Prompt | Intake::Skill { .. }) {
            return self
                .drive_local_v2(
                    rpc,
                    share,
                    message_id,
                    LocalInput::Client(Box::new(prepared)),
                    intake,
                    turn_cancel,
                )
                .await;
        }
        let (done_tx, done_rx) = oneshot::channel();
        self.inner
            .pump
            .lock()
            .expect("event pump")
            .as_ref()
            .expect("pump")
            .waiters
            .lock()
            .expect("pump waiters")
            .insert(message_id.clone(), TurnWaiter::Standard(done_tx));
        let client_submission = prepared.client_submission.with_turn_cancel(client_cancel);
        let (accepted_rx, _outcome_rx) = if let Intake::Skill { name, args } = intake {
            self.inner
                .handle
                .submit_skill_client(
                    message_id.clone(),
                    name,
                    args,
                    prepared.text,
                    client_submission,
                )
                .map_err(ProtocolError::internal)?
        } else {
            self.inner
                .handle
                .prompt_client_with_images(
                    message_id.clone(),
                    prepared.text,
                    prepared.images,
                    client_submission,
                )
                .map_err(ProtocolError::internal)?
        };
        let release_id = message_id.clone();
        let handle = Arc::clone(&self.inner.handle);
        let lease = TurnLease::hold(
            self.inner.owner.clone(),
            message_id.clone(),
            generation,
            move || {
                handle.send(SessionCommand::ReleaseTurn {
                    prompt_id: release_id,
                });
            },
        );
        share.hold_lease(lease);
        tokio::pin!(accepted_rx);
        let accepted = tokio::select! {
            biased;
            result = accepted_rx.as_mut() => result,
            _ = self.v2_cancel_wait(rpc) => accepted_rx.await,
        };
        match accepted {
            Ok(Ok(accepted)) => {
                self.reply_v2(rpc, Ok(v2::PromptResponse::new(accepted.message_id)))?;
            }
            Ok(Err(
                rejection @ (PromptInsertError::NotInserted
                | PromptInsertError::NotInsertedCleanupUnconfirmed),
            )) => {
                self.forget_waiter(&message_id);
                let error = if rejection == PromptInsertError::NotInserted && self.v2_cancelled(rpc)
                {
                    cancelled_error()
                } else {
                    ProtocolError::internal(rejection.to_string())
                };
                self.reply_v2(rpc, Err(error))?;
                share.finish();
                return Ok(());
            }
            Ok(Err(PromptInsertError::CommitUnknown)) => {
                self.forget_waiter(&message_id);
                self.abandon_v2(rpc);
                (self.inner.links.close_connection)();
                share.hold_unfinished();
                return Ok(());
            }
            Err(_) => {
                self.forget_waiter(&message_id);
                let error = if self.v2_cancelled(rpc) {
                    cancelled_error()
                } else {
                    ProtocolError::internal("prompt receipt closed")
                };
                self.reply_v2(rpc, Err(error))?;
                share.hold_unfinished();
                return Ok(());
            }
        }
        match done_rx.await {
            Ok(TurnDone::Finished(done)) => {
                share.submitted(&done.tickets);
                let barrier = self.inner.links.outbox.barrier(&done.tickets).await;
                let _ = done.ack.send(barrier.is_ok());
                if let Err(error) = barrier {
                    share.hold_unfinished();
                    return Err(error);
                }
            }
            Ok(TurnDone::TerminalUnsent) => {
                // Idle never reached the client. Keep the session slot and do
                // not ReleaseTurn, or the shell starts the next queued prompt.
                share.hold_unfinished();
                return Ok(());
            }
            Err(_) => {
                share.hold_unfinished();
                return Ok(());
            }
        };
        share.finish();
        Ok(())
    }

    /// Hold one connection foreground slot for this session's running turn and
    /// its queue. A prompt that only waits does not take another slot.
    fn share_foreground(&self) -> AcpResult<ForegroundShare> {
        self.share_foreground_with(RpcToken::fresh(), false)
    }

    fn share_foreground_for_response(&self, rpc: RpcToken) -> AcpResult<ForegroundShare> {
        self.share_foreground_with(rpc, true)
    }

    fn share_foreground_with(
        &self,
        rpc: RpcToken,
        expects_response: bool,
    ) -> AcpResult<ForegroundShare> {
        let service = self.receipt_service()?;
        let _mutation = self.enter_mutation()?;
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(ProtocolError::invalid_request("session is closed"));
        }
        let mut gate = self.inner.v2_foreground.lock().expect("v2 foreground");
        if gate.inflight > 0 || self.inner.busy.load(Ordering::SeqCst) {
            return Err(ProtocolError::invalid_request(
                "session already has an active prompt",
            ));
        }
        if gate.slot.is_none() {
            if !self.inner.links.turns.try_acquire() {
                return Err(ProtocolError::invalid_request("foreground turn limit"));
            }
            gate.slot = Some(SlotGuard {
                turns: Arc::clone(&self.inner.links.turns),
            });
        }
        gate.inflight = 1;
        self.inner.busy.store(true, Ordering::SeqCst);
        *self.inner.turn_cancel.lock().expect("turn cancel") = ClientTurnCancel::default();
        drop(gate);
        service.retain_receipt(
            rpc,
            &self.inner.handle.session_id(),
            crate::session_lifecycle::ReceiptOwner::foreground(ForegroundOwner {
                inner: Arc::clone(&self.inner),
            }),
        );
        Ok(ForegroundShare {
            inner: Arc::clone(&self.inner),
            service: service.link(),
            rpc,
            started: AtomicBool::new(false),
            expects_response,
        })
    }

    fn start_pump(&self) -> (Arc<EventPump>, bool) {
        let mut slot = self.inner.pump.lock().expect("event pump");
        if let Some(pump) = slot.clone() {
            return (pump, false);
        }
        let pump = Arc::new(EventPump {
            waiters: Mutex::new(HashMap::new()),
            ready: AtomicBool::new(false),
            ready_notify: Notify::new(),
            idle: AtomicBool::new(false),
            idle_notify: Notify::new(),
        });
        *slot = Some(Arc::clone(&pump));
        (pump, true)
    }

    async fn ensure_v1_pump(&self) -> AcpResult<()> {
        let (pump, created) = self.start_pump();
        if !created {
            return Ok(());
        }
        let mut rx = match self.inner.handle.subscribe() {
            Ok(rx) => rx,
            Err(_) => {
                self.inner.pump_finished.store(true, Ordering::SeqCst);
                return Err(ProtocolError::internal(
                    "session event receiver unavailable",
                ));
            }
        };
        let (tx, mut commands) = mpsc::unbounded_channel();
        *self.inner.v1_pump_tx.lock().expect("v1 pump") = Some(tx);
        let inner = self.inner.clone();
        let idle_pump = Arc::clone(&pump);
        pump.ready.store(true, Ordering::SeqCst);
        pump.ready_notify.notify_waiters();
        tokio::spawn(async move {
            let cell = SessionCell {
                inner: inner.clone(),
            };
            let mut returned = std::collections::VecDeque::new();
            let mut stream_closed = false;
            let mut eof_command_sender = None;
            let mut unconfirmed = None;
            // At most one non-completion command is deferred while a child
            // projection or physical write is pending; its FIFO position is
            // preserved before reading any later command.
            let mut deferred_command = None;
            loop {
                let ready = inner.live_notify.notified();
                tokio::pin!(ready);
                ready.as_mut().enable();
                if inner.live_ready.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = &mut ready => {},
                    _ = inner.pump_stop.cancelled() => {
                        drop(rx);
                        inner.pump_finished.store(true, Ordering::SeqCst);
                        inner.pump_done.notify_waiters();
                        return;
                    }
                }
            }
            loop {
                #[cfg(test)]
                {
                    let latch = inner
                        .v1_budget_latch
                        .lock()
                        .expect("v1 budget latch")
                        .take();
                    if let Some(latch) = latch {
                        latch.exhaust().await;
                    }
                }
                // Completion acknowledgements must not starve behind a busy
                // producer that continually leaves events ready to receive.
                let command = if let Some(command) = deferred_command.take() {
                    Some(command)
                } else {
                    // An unpublished return can still be draining its old
                    // receiver. Poll the command queue without blocking a thread.
                    let can_dispatch = inner.v1_active.lock().pending_handoffs == 0;
                    tokio::select! {
                        biased;
                        command = commands.recv() => {
                            let Some(command) = command else { break; };
                            Some(command)
                        }
                        _ = std::future::ready(()), if can_dispatch => None,
                    }
                };
                if let Some(command) = command {
                    if handle_v1_pump_command(
                        &inner,
                        command,
                        &mut rx,
                        &mut unconfirmed,
                        &mut returned,
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                }
                if inner.pump_stop.is_cancelled()
                    && returned.is_empty()
                    && seal_v1_pump_if_idle(&inner)
                {
                    break;
                }
                let event = if let Some(event) = returned.pop_front() {
                    idle_pump.idle.store(false, Ordering::SeqCst);
                    Some(event)
                } else if let Ok(event) = rx.try_recv() {
                    idle_pump.idle.store(false, Ordering::SeqCst);
                    Some(DequeuedEvent::from_receiver(event, &rx))
                } else {
                    idle_pump.idle.store(true, Ordering::SeqCst);
                    idle_pump.idle_notify.notify_waiters();
                    let can_stop = inner.v1_active.lock().can_stop();
                    #[cfg(test)]
                    let entered = {
                        let latch = inner.v1_idle_latch.lock().expect("v1 idle latch").take();
                        match latch {
                            Some(latch) => latch.pause(can_stop).await,
                            None => None,
                        }
                    };
                    let command = commands.recv();
                    #[cfg(test)]
                    let command = receipt_owner_tests::observe_v1_idle_poll(command, entered);
                    tokio::select! {
                        biased;
                        command = command => {
                            let Some(command) = command else { break; };
                            if handle_v1_pump_command(
                                &inner, command, &mut rx, &mut unconfirmed, &mut returned,
                            ).await {
                                break;
                            }
                            continue;
                        }
                        _ = inner.pump_stop.cancelled(), if can_stop => {
                            if returned.is_empty() && seal_v1_pump_if_idle(&inner) {
                                break;
                            }
                            continue;
                        }
                        _ = inner.v1_active.changed.notified() => continue,
                        event = rx.recv(), if !stream_closed => {
                            if event.is_none() {
                                stream_closed = true;
                                let mut active = inner.v1_active.lock();
                                // Prevent registration after EOF. Keep servicing
                                // the old holder and replay until orderly stop.
                                eof_command_sender =
                                    inner.v1_pump_tx.lock().expect("v1 pump").take();
                                active.sender.take();
                            }
                            event.map(|event| DequeuedEvent::from_receiver(event, &rx))
                        }
                    }
                };
                if event.is_some() {
                    idle_pump.idle.store(false, Ordering::SeqCst);
                }
                let Some(mut packet) = event else {
                    continue;
                };
                let token = packet.token;
                let stop = protocol::with_content_workspace(packet.workspace.clone(), async {
                    if let SessionEvent::ForkBarrier { done } = &packet.event {
                        if let Some(done) = done.lock().expect("fork barrier").take() {
                            let _ = done.send(());
                        }
                        finish_token(&mut rx, token);
                        return false;
                    }
                    if matches!(&packet.event, SessionEvent::OutputBarrier { .. }) {
                        #[cfg(test)]
                        let barrier_probe =
                            receipt_owner_tests::pause_v1_output_barrier(&inner, &packet).await;
                        let idle_prefix_confirmed = {
                            let active = inner.v1_active.lock();
                            if active.pending_handoffs != 0 {
                                drop(active);
                                #[cfg(test)]
                                if let Some(probe) = barrier_probe {
                                    probe.pending(&rx, &packet);
                                }
                                returned.push_front(packet);
                                return false;
                            }
                            if let Some(active) = active.sender.as_ref() {
                                match active.send(packet) {
                                    Ok(()) => return false,
                                    Err(error) => packet = error.0,
                                }
                                false
                            } else {
                                // With no active ACP consumer, this pump physically
                                // confirms each preceding packet before reading the
                                // next. A client reserving its foreground slot does
                                // not own the currently running background wake.
                                (!inner.busy.load(Ordering::SeqCst) || {
                                    let cursor =
                                        inner.root_cursor.lock().expect("root source cursor");
                                    !cursor.closed
                                        && cursor.owns_background_wake(packet.source.as_deref())
                                }) && unconfirmed.is_none()
                                    && deferred_command.is_none()
                                    && rx.confirmed_prefix_before(token)
                            }
                        };
                        if let SessionEvent::OutputBarrier { receipt } = &packet.event {
                            if idle_prefix_confirmed {
                                receipt.confirm();
                            } else {
                                receipt.abandon();
                            }
                        }
                        finish_token(&mut rx, token);
                        return false;
                    }
                    let child_projection = service_v1_finished_while(
                        cell.project_child(&packet.event, token, packet.presentation.as_deref()),
                        &mut commands,
                        &mut rx,
                        &mut deferred_command,
                        unconfirmed.is_none(),
                    )
                    .await;
                    match child_projection {
                        Ok(Some((tickets, emitted))) => {
                            packet.writes = tickets;
                            if !flush_pending_journal(&inner) {
                                consumer_fault(
                                    &inner,
                                    ProtocolError::internal("child journal append not confirmed"),
                                );
                                merge_tickets(&mut unconfirmed, packet.writes.clone());
                                returned.push_front(packet);
                                return true;
                            }
                            if let Err(error) = service_v1_finished_while(
                                inner.links.outbox.barrier(&packet.writes),
                                &mut commands,
                                &mut rx,
                                &mut deferred_command,
                                unconfirmed.is_none(),
                            )
                            .await
                            {
                                consumer_fault(&inner, error);
                                merge_tickets(&mut unconfirmed, packet.writes.clone());
                                returned.push_front(packet);
                                return true;
                            }
                            let projection =
                                inner.subagents.lock().expect("subagent projection").clone();
                            if let Some(p) = projection {
                                service_v1_finished_while(
                                    p.confirm_receipt(token),
                                    &mut commands,
                                    &mut rx,
                                    &mut deferred_command,
                                    unconfirmed.is_none(),
                                )
                                .await;
                            }
                            confirm_child_write(packet.event, emitted);
                            finish_token(&mut rx, token);
                            return false;
                        }
                        Err(error) => {
                            consumer_fault_for_event(&inner, error, &packet.event);
                            packet.writes.extend(cell.take_child_writes());
                            merge_tickets(&mut unconfirmed, packet.writes.clone());
                            returned.push_front(packet);
                            return true;
                        }
                        Ok(None) => {}
                    }
                    // Test only: discard one genuine actor event before it reaches
                    // the active v1 consumer, using the normal receipt/token owners.
                    #[cfg(test)]
                    if let SessionEvent::ToolTerminalAvailable {
                        call_id,
                        terminal_id,
                        ..
                    } = &packet.event
                    {
                        let probe = inner.v1_discard_terminal_once.lock().unwrap().take();
                        if let Some(probe) = probe {
                            let ids = (call_id.clone(), terminal_id.clone());
                            confirm_packet_terminal_writes(&mut packet, false);
                            finish_token(&mut rx, token);
                            let _ = probe.send(ids);
                            return false;
                        }
                    }
                    #[cfg(test)]
                    if let Some(resume) =
                        receipt_owner_tests::pause_before_v1_dispatch(&inner, &packet)
                    {
                        let _ = resume.await;
                    }
                    #[cfg(test)]
                    if let Some((probe, observation)) =
                        receipt_owner_tests::observe_v1_detach_dispatch(&inner, &packet, &rx)
                    {
                        probe.reach(observation).await;
                    }
                    #[cfg(test)]
                    let send_observer =
                        match receipt_owner_tests::observe_v1_sender(&inner, &packet, &rx) {
                            Some((resume, observed)) => {
                                let _ = resume.await;
                                Some(observed)
                            }
                            None => None,
                        };
                    #[cfg(test)]
                    let had_active;
                    let (unsent, handoff_pending) = {
                        // Check for an older prefix and route under the same
                        // gate that removes the active sender.
                        let active = inner.v1_active.lock();
                        let handoff_pending = active.pending_handoffs != 0;
                        #[cfg(test)]
                        {
                            had_active = active.sender.is_some();
                        }
                        let unsent = if handoff_pending {
                            Some(packet)
                        } else {
                            match active.sender.as_ref() {
                                Some(active) => active.send(packet).err().map(|error| error.0),
                                None => Some(packet),
                            }
                        };
                        (unsent, handoff_pending)
                    };
                    #[cfg(test)]
                    if let Some(observed) = send_observer {
                        use receipt_owner_tests::V1SenderOutcome;

                        let outcome = if handoff_pending {
                            V1SenderOutcome::HandoffPending
                        } else if unsent.is_none() {
                            V1SenderOutcome::Sent
                        } else if had_active {
                            V1SenderOutcome::Closed
                        } else {
                            V1SenderOutcome::NoActive
                        };
                        let _ = observed.send(outcome);
                    }
                    let Some(mut packet) = unsent else {
                        return false;
                    };
                    if handoff_pending {
                        returned.push_front(packet);
                        return false;
                    }
                    if let Err(error) = admit_root_envelope(&inner, &mut packet).await {
                        let rejected = matches!(packet.event, SessionEvent::ConfigCommitted { .. })
                            && error
                                .message
                                .contains("injected config notification rejection");
                        consumer_fault_for_event(&inner, error, &packet.event);
                        merge_tickets(&mut unconfirmed, packet.writes.clone());
                        returned.push_front(packet);
                        if rejected {
                            (inner.links.close_connection)();
                        }
                        return true;
                    }
                    if let Err(error) = inner.links.outbox.barrier(&packet.writes).await {
                        consumer_fault(&inner, error);
                        merge_tickets(&mut unconfirmed, packet.writes.clone());
                        returned.push_front(packet);
                        return true;
                    }
                    let emitted = !packet.root_rejected && !packet.writes.is_empty();
                    confirm_packet_terminal_writes(&mut packet, emitted);
                    if let Some((prompt_id, TurnOutcome::WaitingUser { .. })) =
                        packet.completed_background_wake(&inner)
                    {
                        let prompt_id = prompt_id.to_owned();
                        // A prompt holder may have registered during this write.
                        // Let it settle its queue entry, or release the wake before
                        // another holder can submit a prompt behind it.
                        let active = inner.v1_active.lock();
                        if active.pending_handoffs != 0 {
                            returned.push_front(packet);
                            return false;
                        }
                        if let Some(sender) = active.sender.as_ref() {
                            if sender.send(packet).is_ok() {
                                return false;
                            }
                        }
                        finish_token(&mut rx, token);
                        inner.handle.send(SessionCommand::ReleaseTurn { prompt_id });
                        return false;
                    }
                    finish_token(&mut rx, token);
                    if packet.root_rejected {
                        return false;
                    }
                    if let SessionEvent::TurnEnded {
                        prompt_id, outcome, ..
                    } = &packet.event
                    {
                        if let Some(waiter) = take_waiter(&inner, prompt_id) {
                            let (ack_tx, ack_rx) = oneshot::channel();
                            let done = TurnDone::Finished(TurnTickets {
                                tickets: packet.writes.clone(),
                                ack: ack_tx,
                                terminal_failed: matches!(
                                    outcome,
                                    TurnOutcome::Error { .. } | TurnOutcome::Cancelled
                                ),
                            });
                            if waiter.send(done).is_ok() {
                                let _ = ack_rx.await;
                            }
                        } else if packet.completed_background_wake(&inner).is_some()
                            || inner.v1_active.lock().sender.is_none()
                        {
                            inner.handle.send(SessionCommand::ReleaseTurn {
                                prompt_id: prompt_id.clone(),
                            });
                        }
                    }
                    false
                })
                .await;
                if stop {
                    break;
                }
            }
            // Close registration and the current event sender before the
            // ordered drain. A live holder can still return on its own clone.
            let consumer_gone = {
                let mut active = inner.v1_active.lock();
                inner.v1_pump_tx.lock().expect("v1 pump").take();
                active.sender.take().is_none()
            };
            drop(eof_command_sender);
            if let Some(command) = deferred_command.take() {
                handle_v1_pump_command(&inner, command, &mut rx, &mut unconfirmed, &mut returned)
                    .await;
            }
            let damaged_idle =
                consumer_gone && unconfirmed.is_some() && inner.pending_journal.is_damaged();
            while let Some(command) = commands.recv().await {
                handle_v1_pump_command(&inner, command, &mut rx, &mut unconfirmed, &mut returned)
                    .await;
            }
            let mut parked = VecDeque::new();
            if unconfirmed.is_some() || !returned.is_empty() {
                parked = std::mem::take(&mut returned);
                if unconfirmed.is_some() {
                    while let Ok(event) = rx.try_recv() {
                        parked.push_back(DequeuedEvent::from_receiver(event, &rx));
                    }
                }
                let mut tickets = unconfirmed.take().unwrap_or_default();
                admit_held_batch(&cell, &inner, &mut rx, &mut tickets, &mut parked).await;
                unconfirmed = Some(tickets);
            }
            if let Some(tickets) = unconfirmed {
                inner
                    .consumer_transport_pending
                    .store(true, Ordering::SeqCst);
                *inner.failed_consumer.lock().await = Some((rx, tickets, Some(parked)));
            } else {
                drop(rx);
            }
            inner.pump_finished.store(true, Ordering::SeqCst);
            inner.pump_done.notify_waiters();
            // No live prompt can receive this permanent projection failure.
            // Only physical transport termination may settle retained writes.
            if damaged_idle {
                (inner.links.close_connection)();
            }
        });
        Ok(())
    }

    async fn ensure_pump(&self) {
        let (pump, created) = self.start_pump();
        if !created {
            loop {
                let notified = pump.ready_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if pump.ready.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        }
        {
            let mut translator = self.inner.usage_v2.lock().expect("v2 usage");
            translator.set_cwd(self.inner.handle.cwd());
            translator.bind_processing(self.inner.handle.processing_admission());
        }
        let inner = Arc::clone(&self.inner);
        let ready = Arc::clone(&pump);
        tokio::spawn(async move {
            let mut rx = {
                let mut slot = inner.events.lock().expect("events");
                match slot.take() {
                    Some(rx) => rx,
                    None => match inner.handle.subscribe() {
                        Ok(rx) => rx,
                        Err(_) => {
                            ready.ready.store(true, Ordering::SeqCst);
                            ready.ready_notify.notify_waiters();
                            inner.pump_finished.store(true, Ordering::SeqCst);
                            inner.pump_done.notify_waiters();
                            return;
                        }
                    },
                }
            };
            ready.ready.store(true, Ordering::SeqCst);
            ready.ready_notify.notify_waiters();
            loop {
                let ready = inner.live_notify.notified();
                tokio::pin!(ready);
                ready.as_mut().enable();
                if inner.live_ready.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = &mut ready => {},
                    _ = inner.pump_stop.cancelled() => {
                        drop(rx);
                        inner.pump_finished.store(true, Ordering::SeqCst);
                        inner.pump_done.notify_waiters();
                        return;
                    }
                }
            }
            let mut tickets = Vec::new();
            let mut reads = Vec::new();
            let mut after_idle = false;
            let mut projection_failed = false;
            let mut child_unconfirmed = None;
            let mut child_held = VecDeque::new();
            let mut native_writes: Option<(Vec<WriteTicket>, Vec<EventWriteToken>, String)> = None;
            #[cfg(feature = "test-support")]
            let mut prompt_pause: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)> = None;
            loop {
                #[cfg(all(test, feature = "test-local-accepted"))]
                {
                    let latch = inner
                        .v2_local_budget_latch
                        .lock()
                        .expect("v2 budget latch")
                        .take();
                    if let Some(latch) = latch {
                        latch.exhaust().await;
                    }
                }
                let event = tokio::select! {
                    biased;
                    _ = inner.pump_stop.cancelled() => break,
                    result = async {
                        if let Some((tickets, _, _)) = native_writes.as_ref() {
                            inner.links.outbox.barrier(tickets).await
                        } else {
                            std::future::pending::<AcpResult<()>>().await
                        }
                    } => {
                        let (pending_tickets, mut pending_reads, prompt_id) = native_writes.take().expect("native write barrier");
                        match result {
                            Ok(()) => {
                                finish_reads(&mut rx, &mut pending_reads);
                                inner.handle.send(SessionCommand::ReleaseTurn { prompt_id });
                                continue;
                            }
                            Err(error) => {
                                consumer_fault(&inner, error);
                                merge_tickets(&mut child_unconfirmed, pending_tickets);
                                break;
                            }
                        }
                    },
                    result = async {
                        if tickets.is_empty() {
                            std::future::pending::<AcpResult<()>>().await
                        } else {
                            observe_written_window(&inner, &tickets).await
                        }
                    } => {
                        match result {
                            Ok(()) => {
                                tickets.clear();
                                #[cfg(feature = "test-support")]
                                if let Some((entered, released)) = prompt_pause.take() {
                                    let _ = entered.send(());
                                    tokio::select! {
                                        _ = released => {}
                                        _ = inner.pump_stop.cancelled() => {}
                                    }
                                }
                                finish_reads(&mut rx, &mut reads);
                                continue;
                            }
                            Err(error) => {
                                consumer_fault(&inner, error);
                                child_unconfirmed = Some(std::mem::take(&mut tickets));
                                break;
                            }
                        }
                    },
                    event = rx.recv() => match event { Some(event) => event, None => break },
                };
                let token = rx.last_write_token();
                let mut packet = DequeuedEvent::from_receiver(event, &rx);
                let stop =
                    protocol::with_content_workspace(rx.processing_workspace(token), async {
                        'event: {
                            let event = &packet.event;
                            if let SessionEvent::ForkBarrier { done } = &event {
                                if let Some(done) = done.lock().expect("fork barrier").take() {
                                    let _ = done.send(());
                                }
                                finish_token(&mut rx, token);
                                break 'event false;
                            }
                            if let SessionEvent::OutputBarrier { receipt } = &event {
                                if let Err(error) =
                                    release_written(&inner, &mut rx, &mut tickets, &mut reads).await
                                {
                                    receipt.abandon();
                                    consumer_fault(&inner, error);
                                    child_unconfirmed = Some(std::mem::take(&mut tickets));
                                    break 'event true;
                                }
                                finish_token(&mut rx, token);
                                receipt.confirm();
                                break 'event false;
                            }
                            match (SessionCell {
                                inner: inner.clone(),
                            })
                            .project_child(
                                event,
                                token,
                                rx.processing_presentation(token).as_deref(),
                            )
                            .await
                            {
                                Ok(Some((child_tickets, emitted))) => {
                                    if !flush_pending_journal(&inner) {
                                        consumer_fault(
                                            &inner,
                                            ProtocolError::internal(
                                                "child journal append not confirmed",
                                            ),
                                        );
                                        child_held.push_back(packet);
                                        merge_tickets(&mut child_unconfirmed, child_tickets);
                                        break 'event true;
                                    }
                                    if let Err(error) =
                                        inner.links.outbox.barrier(&child_tickets).await
                                    {
                                        consumer_fault(&inner, error);
                                        // Retain the exact dequeued packet as well as its
                                        // tickets. A timeout need not terminate transport;
                                        // close must retry this packet and drain successors.
                                        child_held.push_back(packet);
                                        child_unconfirmed = Some(child_tickets);
                                        break 'event true;
                                    }
                                    let projection = inner
                                        .subagents
                                        .lock()
                                        .expect("subagent projection")
                                        .clone();
                                    if let Some(p) = projection {
                                        p.confirm_receipt(token).await;
                                    }
                                    confirm_child_write(packet.event, emitted);
                                    finish_token(&mut rx, token);
                                    break 'event false;
                                }
                                Err(error) => {
                                    consumer_fault(&inner, error);
                                    let pending = (SessionCell {
                                        inner: inner.clone(),
                                    })
                                    .take_child_writes();
                                    if let Err(error) = inner.links.outbox.barrier(&pending).await {
                                        consumer_fault(&inner, error);
                                    }
                                    // Same as the v1 Err arm: keep the envelope until the
                                    // suffix has a ticket. Do not Discard or finish early.
                                    child_held.push_back(packet);
                                    merge_tickets(&mut child_unconfirmed, pending);
                                    break 'event true;
                                }
                                Ok(None) => {}
                            }
                            if let Some(token) = token {
                                reads.push(token);
                            }
                            let ended = matches!(
                                &packet.event,
                                SessionEvent::TurnEnded { .. }
                                    | SessionEvent::PromptCompletedBeforeStart {
                                        report_idle: true,
                                        ..
                                    }
                            );
                            let prompt_id = match &packet.event {
                                SessionEvent::TurnEnded { prompt_id, .. }
                                | SessionEvent::PromptCompletedBeforeStart {
                                    prompt_id,
                                    report_idle: true,
                                    ..
                                } => Some(prompt_id.clone()),
                                _ => None,
                            };
                            let prior_tickets = tickets.len();
                            if let Err(error) = admit_root_envelope(&inner, &mut packet).await {
                                consumer_fault(&inner, error);
                                for ticket in &packet.writes {
                                    if !tickets.contains(ticket) {
                                        tickets.push(*ticket);
                                    }
                                }
                                if matches!(&packet.event, SessionEvent::ConfigCommitted { .. }) {
                                    (inner.links.close_connection)();
                                }
                                child_held.push_back(packet);
                                child_unconfirmed = Some(std::mem::take(&mut tickets));
                                break 'event true;
                            }
                            if matches!(&packet.event, SessionEvent::ToolTerminalAvailable { .. })
                                || packet
                                    .root_updates
                                    .as_ref()
                                    .is_some_and(|u| !u.terminal_refs.is_empty())
                            {
                                if !packet.root_rejected && !packet.writes.is_empty() {
                                    if let Err(error) =
                                        inner.links.outbox.barrier(&packet.writes).await
                                    {
                                        consumer_fault(&inner, error);
                                        child_held.push_back(packet);
                                        child_unconfirmed = Some(std::mem::take(&mut tickets));
                                        break 'event true;
                                    }
                                }
                                let emitted = !packet.root_rejected && !packet.writes.is_empty();
                                confirm_packet_terminal_writes(&mut packet, emitted);
                            }
                            if packet.root_rejected {
                                reads.retain(|read| Some(*read) != token);
                                finish_token(&mut rx, token);
                                break 'event false;
                            }
                            if root_turn_start(&packet.event).is_some() {
                                #[cfg(feature = "test-support")]
                                if matches!(packet.event, SessionEvent::PromptStarted { .. }) {
                                    prompt_pause = inner
                                        .v2_prompt_release_pause
                                        .lock()
                                        .expect("prompt pause")
                                        .take();
                                }
                                after_idle = false;
                                projection_failed = false;
                            }
                            for ticket in &packet.writes {
                                if !tickets.contains(ticket) {
                                    tickets.push(*ticket);
                                }
                            }
                            let event = &packet.event;
                            let idle_required = packet.root_idle;
                            let idle_sent = packet.root_idle;
                            if matches!(event, SessionEvent::CommandsChanged { .. }) {
                                if let Err(error) =
                                    release_written(&inner, &mut rx, &mut tickets, &mut reads).await
                                {
                                    consumer_fault(&inner, error);
                                    child_unconfirmed = Some(std::mem::take(&mut tickets));
                                    break 'event true;
                                }
                                break 'event false;
                            }
                            if ended {
                                if let SessionEvent::TurnEnded {
                                    outcome: TurnOutcome::Error { message },
                                    ..
                                } = &event
                                {
                                    if message.contains(shell::COMPACTION_TERMINAL_UNDELIVERED) {
                                        (inner.links.close_connection)();
                                    }
                                }
                                let terminal_ok =
                                    (!idle_required || idle_sent) && !projection_failed;
                                if terminal_ok {
                                    if let Some(prompt_id) = prompt_id {
                                        let (ack_tx, ack_rx) = oneshot::channel();
                                        let done = TurnDone::Finished(TurnTickets {
                                            tickets: tickets.clone(),
                                            ack: ack_tx,
                                            terminal_failed: matches!(
                                                event,
                                                SessionEvent::TurnEnded {
                                                    outcome: TurnOutcome::Error { .. }
                                                        | TurnOutcome::Cancelled,
                                                    ..
                                                }
                                            ),
                                        });
                                        let confirmed =
                                            if let Some(waiter) = take_waiter(&inner, &prompt_id) {
                                                if waiter.send(done).is_ok() {
                                                    // A stop request is not a failed write. The
                                                    // waiter owns the real barrier until it
                                                    // confirms or is dropped; close is bounded
                                                    // without aborting this consumer.
                                                    ack_rx.await.unwrap_or(false)
                                                } else {
                                                    false
                                                }
                                            } else {
                                                // Native producers have no SDK waiter. Keep the
                                                // source and exact tickets in this pump, while
                                                // allowing idle control updates to be admitted.
                                                if native_writes.is_some() {
                                                    consumer_fault(
                                                        &inner,
                                                        ProtocolError::internal(
                                                            "overlapping native write barriers",
                                                        ),
                                                    );
                                                    child_unconfirmed =
                                                        Some(std::mem::take(&mut tickets));
                                                    break 'event true;
                                                }
                                                native_writes = Some((
                                                    std::mem::take(&mut tickets),
                                                    std::mem::take(&mut reads),
                                                    prompt_id,
                                                ));
                                                after_idle = true;
                                                break 'event false;
                                            };
                                        if !confirmed {
                                            consumer_fault(
                                                &inner,
                                                ProtocolError::internal(
                                                    "root write not confirmed; retry close",
                                                ),
                                            );
                                            child_unconfirmed = Some(std::mem::take(&mut tickets));
                                            break 'event true;
                                        }
                                        tickets.clear();
                                    }
                                    finish_reads(&mut rx, &mut reads);
                                } else {
                                    if let Err(error) =
                                        release_written(&inner, &mut rx, &mut tickets, &mut reads)
                                            .await
                                    {
                                        consumer_fault(&inner, error);
                                        child_unconfirmed = Some(std::mem::take(&mut tickets));
                                        break 'event true;
                                    }
                                    if let Some(prompt_id) = prompt_id {
                                        if let Some(waiter) = take_waiter(&inner, &prompt_id) {
                                            let _ = waiter.send(TurnDone::TerminalUnsent);
                                        }
                                    }
                                }
                                after_idle = true;
                            } else if !after_idle && written_window_due(&inner, tickets.len()) {
                                // Source reservations stay live until their actual frames
                                // are flushed, but need not wait for the whole turn. A
                                // bounded written window also lets a paused output reader
                                // acquire budget before it can finish the command.
                                #[cfg(any(test, feature = "test-support"))]
                                inner
                                    .v2_written_window_entries
                                    .fetch_add(1, Ordering::SeqCst);
                                if let Err(error) =
                                    release_written(&inner, &mut rx, &mut tickets, &mut reads).await
                                {
                                    consumer_fault(&inner, error);
                                    child_unconfirmed = Some(std::mem::take(&mut tickets));
                                    break 'event true;
                                }
                            } else if after_idle && tickets.len() == prior_tickets {
                                // A no-output queue/control event cannot flush or refund the
                                // retained Native root prefix. Discard only this payload.
                                if token.is_some() {
                                    reads.pop();
                                }
                                finish_token(&mut rx, token);
                            } else if after_idle {
                                if let Err(error) =
                                    release_written(&inner, &mut rx, &mut tickets, &mut reads).await
                                {
                                    consumer_fault(&inner, error);
                                    child_unconfirmed = Some(std::mem::take(&mut tickets));
                                    break 'event true;
                                }
                            }
                            false
                        }
                    })
                    .await;
                if stop {
                    break;
                }
            }
            if let Some((pending_tickets, mut pending_reads, _)) = native_writes.take() {
                match inner.links.outbox.barrier(&pending_tickets).await {
                    Ok(()) => finish_reads(&mut rx, &mut pending_reads),
                    Err(error) => {
                        consumer_fault(&inner, error);
                        merge_tickets(&mut child_unconfirmed, pending_tickets);
                    }
                }
            }
            if !tickets.is_empty() {
                if let Err(error) = release_written(&inner, &mut rx, &mut tickets, &mut reads).await
                {
                    consumer_fault(&inner, error);
                    child_unconfirmed
                        .get_or_insert_with(Vec::new)
                        .extend(std::mem::take(&mut tickets));
                }
            }
            let damaged_idle = child_unconfirmed.is_some()
                && inner.pending_journal.is_damaged()
                && inner.v2_foreground.lock().expect("foreground").inflight == 0;
            if let Some(pump) = inner.pump.lock().expect("event pump").as_ref() {
                for (_, waiter) in pump.waiters.lock().expect("pump waiters").drain() {
                    let _ = waiter.into_sender().send(TurnDone::TerminalUnsent);
                }
            }
            if let Some(tickets) = child_unconfirmed {
                let held = if child_held.is_empty() {
                    None
                } else {
                    Some(child_held)
                };
                inner
                    .consumer_transport_pending
                    .store(true, Ordering::SeqCst);
                *inner.failed_consumer.lock().await = Some((rx, tickets, held));
            } else {
                drop(rx);
            }
            inner.pump_finished.store(true, Ordering::SeqCst);
            inner.pump_done.notify_waiters();
            if damaged_idle {
                (inner.links.close_connection)();
            }
        });
        loop {
            let notified = pump.ready_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if pump.ready.load(Ordering::SeqCst) {
                break;
            }
            notified.await;
        }
    }

    fn v2_cancelled(&self, rpc: RpcToken) -> bool {
        self.inner
            .cancels_v2
            .lock()
            .expect("v2 cancels")
            .get(&rpc.raw())
            .is_some_and(RequestCancellation::is_cancelled)
    }

    async fn v2_cancel_wait(&self, rpc: RpcToken) {
        let cancel = self
            .inner
            .cancels_v2
            .lock()
            .expect("v2 cancels")
            .get(&rpc.raw())
            .cloned();
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    }

    fn forget_waiter(&self, prompt_id: &str) {
        if let Some(pump) = self.inner.pump.lock().expect("event pump").clone() {
            pump.waiters.lock().expect("pump waiters").remove(prompt_id);
        }
    }

    fn abandon_v2(&self, rpc: RpcToken) {
        self.inner
            .cancels_v2
            .lock()
            .expect("v2 cancels")
            .remove(&rpc.raw());
        self.inner
            .replies_v2
            .lock()
            .expect("v2 replies")
            .remove(&rpc.raw());
    }

    fn reply_v2(
        &self,
        rpc: RpcToken,
        result: Result<v2::PromptResponse, ProtocolError>,
    ) -> AcpResult<()> {
        self.inner
            .cancels_v2
            .lock()
            .expect("v2 cancels")
            .remove(&rpc.raw());
        let reply = self
            .inner
            .replies_v2
            .lock()
            .expect("v2 replies")
            .remove(&rpc.raw());
        let Some(reply) = reply else {
            return Err(ProtocolError::internal("prompt reply was already sent"));
        };
        let ticket = self.inner.links.outbox.enqueue_reply(rpc, &reply.wire_id)?;
        self.receipt_service()?.submit_receipt(rpc, vec![ticket]);
        if let Err(error) = (reply.send)(result) {
            self.inner.links.outbox.release_unsent(ticket);
            return Err(ProtocolError::internal(error.to_string()));
        }
        Ok(())
    }

    async fn drive_turn(
        &self,
        rpc: RpcToken,
        prompt_id: &str,
        turn_cancel: CancellationToken,
        mut accepted_rx: oneshot::Receiver<Result<chat::PromptAccepted, PromptInsertError>>,
        outcome_rx: oneshot::Receiver<TurnOutcome>,
        events: &mut EventHold<'_>,
    ) -> AcpResult<()> {
        let outcome_rx = outcome_rx;
        tokio::pin!(outcome_rx);
        let mut accepted = false;
        let mut outcome = None;
        let mut ended = None;
        let mut cause = None;
        let mut tickets = Vec::new();
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            if accepted && outcome.is_some() && ended.is_some() {
                break;
            }
            tokio::select! {
                biased;
                result = &mut accepted_rx, if !accepted => {
                    match result {
                        Ok(Ok(_)) => accepted = true,
                        failed => {
                            let message = match failed {
                                Ok(Err(error)) => error.to_string(),
                                _ => "prompt receipt closed".into(),
                            };
                            return self.finish(
                                rpc,
                                Err(ProtocolError::internal(message)),
                                Some(events),
                                tickets,
                            ).await;
                        }
                    }
                }
                result = outcome_rx.as_mut(), if accepted && outcome.is_none() => {
                    match result {
                        Ok(value) => outcome = Some(value),
                        Err(_) => {
                            return self.finish(
                                rpc,
                                Err(ProtocolError::internal("session actor closed")),
                                Some(events),
                                tickets,
                            ).await;
                        }
                    }
                }
                event = recv_event(events) => {
                    let Some(packet) = event else {
                        return self.finish(
                            rpc,
                            Err(ProtocolError::internal("session actor closed")),
                            Some(events),
                            tickets,
                        ).await;
                    };

                    let barrier = match &packet.event {
                        SessionEvent::OutputBarrier { receipt } => Some(receipt.clone()),
                        _ => None,
                    };
                    if let Some(receipt) = barrier {
                        #[cfg(any(test, feature = "test-support"))]
                        self.inner.v1_barrier_entries.fetch_add(1, Ordering::SeqCst);
                        if let Err(error) = self.inner.links.outbox.barrier(&tickets).await {
                            receipt.abandon();
                            consumer_fault(&self.inner, error.clone());
                            return self.finish(rpc, Err(error), Some(events), tickets).await;
                        }
                        if let Err(error) = events.finish_all_confirmed().await {
                            receipt.abandon();
                            consumer_fault(&self.inner, error.clone());
                            return self.finish(rpc, Err(error), Some(events), tickets).await;
                        }
                        tickets.clear();
                        receipt.confirm();
                        continue;
                    }

                    let result = loop {
                        let result = protocol::with_content_workspace(packet.workspace.clone(), async {
                            let result = admit_root_envelope(&self.inner, packet).await;
                            if result.is_ok() && !packet.root_rejected {
                                match &packet.event {
                                    SessionEvent::Stopped { prompt_id: id, cause: stopped } if id == prompt_id => cause = Some(stopped.clone()),
                                    SessionEvent::TurnEnded { prompt_id: id, outcome: turn, ..} if id == prompt_id => ended = Some(turn.clone()),
                                    _ => {}
                                }
                            }
                            for ticket in &packet.writes { if !tickets.contains(ticket) { tickets.push(*ticket); } }
                            result
                        }).await;
                        if matches!(&packet.event, SessionEvent::ConfigCommitted { .. })
                            || !result.as_ref().is_err_and(|error| error.message == "outbound budget exceeded") {
                            break result;
                        }
                        // The same prepared source and its admitted prefix stay
                        // owned in `packet`. Wait for a real earlier write to
                        // make room before retrying its untouched suffix.
                        let control = self.inner.links.outbox.control();
                        let pending = tickets.iter().copied().find(|ticket| control.ticket_flush(*ticket).is_none());
                        let Some(pending) = pending else { break result; };
                        if let Err(error) = self.inner.links.outbox.written(pending).await {
                            break Err(error);
                        }
                    };
                    if let Err(error) = result {
                        consumer_fault_for_event(&self.inner, error.clone(), &packet.event);
                        return self.finish(rpc, Err(error), Some(events), tickets).await;
                    }
                    if matches!(&packet.event, SessionEvent::ToolTerminalAvailable { .. })
                        || packet
                            .root_updates
                            .as_ref()
                            .is_some_and(|u| !u.terminal_refs.is_empty())
                    {
                        if !packet.root_rejected && !packet.writes.is_empty() {
                            if let Err(error) = self.inner.links.outbox.barrier(&packet.writes).await {
                                consumer_fault(&self.inner, error.clone());
                                return self.finish(rpc, Err(error), Some(events), tickets).await;
                            }
                        }
                        let emitted = !packet.root_rejected && !packet.writes.is_empty();
                        confirm_packet_terminal_writes(packet, emitted);
                    }
                    // The actor cannot admit this prompt until the wake's exact
                    // terminal and preceding writes have been acknowledged.
                    let wake = packet.completed_background_wake(&self.inner).map(|(id, outcome)| {
                        (id.to_owned(), matches!(outcome, TurnOutcome::WaitingUser { .. }))
                    });
                    if wake.is_some() || written_window_due(&self.inner, tickets.len()) {
                        if let Err(error) = self.inner.links.outbox.barrier(&tickets).await {
                            consumer_fault(&self.inner, error.clone());
                            return self.finish(rpc, Err(error), Some(events), tickets).await;
                        }
                        // The pump owns the receiver; return only the exact
                        // tokens whose entire ticket prefix actually flushed.
                        if let Err(error) = events.finish_all_confirmed().await {
                            consumer_fault(&self.inner, error.clone());
                            return self.finish(rpc, Err(error), Some(events), tickets).await;
                        }
                        if let Some((wake_id, waiting_user)) = wake {
                            if waiting_user && !accepted {
                                self.inner.handle.queue_remove(prompt_id.to_owned());
                            }
                            self.inner.handle.send(SessionCommand::ReleaseTurn { prompt_id: wake_id });
                        }
                        tickets.clear();
                    }
                }
                _ = sleep_deadline(deadline), if deadline.is_some() => break,
            }
            if (outcome.is_some() || ended.is_some()) && deadline.is_none() {
                deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
            }
        }
        let Some(outcome) = outcome.or(ended) else {
            return self
                .finish(
                    rpc,
                    Err(ProtocolError::internal("turn ended without an outcome")),
                    Some(events),
                    tickets,
                )
                .await;
        };
        let undelivered_terminal = matches!(
            &outcome,
            TurnOutcome::Error { message } if message.contains(shell::COMPACTION_TERMINAL_UNDELIVERED)
        );
        let response = classify_stop(&outcome, cause.as_ref(), turn_cancel.is_cancelled())
            .map(v1::PromptResponse::new);
        let finished = self.finish(rpc, response, Some(events), tickets).await;
        if undelivered_terminal {
            (self.inner.links.close_connection)();
        }
        finished
    }

    fn emit(
        &self,
        session_id: &v1::SessionId,
        mut update: v1::SessionUpdate,
    ) -> AcpResult<Option<WriteTicket>> {
        let mut _identity_copy = None;
        {
            let displays = self
                .inner
                .history_displays
                .lock()
                .expect("history displays");
            let pair = match &mut update {
                v1::SessionUpdate::AgentMessageChunk(chunk)
                    if chunk
                        .message_id
                        .as_ref()
                        .is_some_and(|id| id.0.as_ref() == "agent") =>
                {
                    Some((chunk, displays.0.as_ref()))
                }
                v1::SessionUpdate::AgentThoughtChunk(chunk)
                    if chunk
                        .message_id
                        .as_ref()
                        .is_some_and(|id| id.0.as_ref() == "thought") =>
                {
                    Some((chunk, displays.1.as_ref()))
                }
                _ => None,
            };
            if let Some((chunk, Some(id))) = pair {
                _identity_copy = Some(root_buffer_owner(
                    &self.inner,
                    id.len().saturating_mul(8).saturating_add(128),
                )?);
                chunk.message_id = Some(v1::MessageId::new(id.value.clone()));
            }
        }
        let note = v1::SessionNotification::new(session_id.clone(), update);
        let params = serde_json::to_value(&note)
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        if !forward_update(&self.inner, &params["update"]) {
            return Ok(None);
        }
        let plan_id = if params["update"]["sessionUpdate"] == "plan" {
            Some(crate::projection::plan_identity(
                &self.inner.handle.session_path(),
                self.inner.history_epoch.load(Ordering::SeqCst),
                &self.inner.links.content_budget,
            )?)
        } else {
            None
        };
        let displays = self
            .inner
            .history_displays
            .lock()
            .expect("history displays");
        let display_id =
            plan_id
                .as_deref()
                .or_else(|| match params["update"]["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") => displays.0.as_ref().map(|id| id.value.as_str()),
                    Some("agent_thought_chunk") => displays.1.as_ref().map(|id| id.value.as_str()),
                    _ => None,
                });
        let row = prepare_public_journal(
            &self.inner,
            crate::ProtocolFlavor::V1,
            display_id,
            &params["update"],
        )?;
        drop(displays);
        let ticket = (self.inner.links.notify)("session/update", params)?;
        row.commit(&self.inner);
        Ok(Some(ticket))
    }

    /// Cancel the running turn, if any. Does not wait on [`Self::prompt_lock`].
    pub async fn cancel_current(&self) -> AcpResult<()> {
        self.cancel_rewind_choice();
        self.inner.turn_cancel.lock().expect("turn cancel").cancel();
        let (tx, rx) = oneshot::channel();
        self.inner.handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: tx,
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
        Ok(())
    }

    async fn finish(
        &self,
        rpc: RpcToken,
        result: Result<v1::PromptResponse, ProtocolError>,
        events: Option<&mut EventHold<'_>>,
        tickets: Vec<WriteTicket>,
    ) -> AcpResult<()> {
        let barrier = if let Some(error) = self.consumer_failure() {
            Err(error)
        } else if !flush_pending_journal(&self.inner) {
            let error = ProtocolError::internal("history projection persistence failed");
            consumer_fault(&self.inner, error.clone());
            Err(error)
        } else {
            self.inner.links.outbox.barrier(&tickets).await
        };
        if let Some(events) = events {
            if barrier.is_ok() {
                #[cfg(test)]
                if let Some((probe, observation)) = receipt_owner_tests::observe_v1_detach_prefix(
                    &self.inner,
                    rpc,
                    events,
                    &tickets,
                ) {
                    probe.reach(observation).await;
                }
                events.finish_all();
                events
                    .detach_after_written(
                        #[cfg(test)]
                        receipt_owner_tests::take_v1_detach_probe(&self.inner),
                    )
                    .await?;
            } else {
                events.unconfirmed(tickets.clone());
            }
        }
        if let Err(error) = barrier {
            consumer_fault(&self.inner, error.clone());
            self.submit_reply(rpc, Err(error.clone()), tickets, true)?;
            return Err(error);
        }
        let _gate = self.inner.links.response_gate.lock().await;
        #[cfg(test)]
        let detach_reply_probe = receipt_owner_tests::take_v1_detach_reply_probe(&self.inner);
        #[cfg(not(test))]
        let detach_reply_probe: Option<()> = None;
        let ticket = self.submit_reply(rpc, result, Vec::new(), detach_reply_probe.is_none())?;
        drop(_gate);
        #[cfg(test)]
        if let Some(probe) = detach_reply_probe {
            self.inner.links.outbox.written(ticket).await?;
            probe.reach(ticket).await;
            return Ok(());
        }
        let _ = ticket;
        Ok(())
    }

    fn submit_reply(
        &self,
        rpc: RpcToken,
        result: Result<v1::PromptResponse, ProtocolError>,
        mut tickets: Vec<WriteTicket>,
        finish_operation: bool,
    ) -> AcpResult<WriteTicket> {
        let wire_id = self
            .inner
            .replies
            .lock()
            .expect("replies")
            .get(&rpc.raw())
            .map(|pending| pending.wire_id.clone())
            .ok_or_else(|| ProtocolError::internal("prompt reply was already sent"))?;
        let ticket = self.inner.links.outbox.enqueue_reply(rpc, &wire_id)?;
        tickets.push(ticket);
        let service = self.receipt_service()?;
        service.submit_receipt(rpc, tickets);
        if finish_operation {
            service.finish_receipt_operation(rpc);
        }
        if let Err(error) = self.send_reply(rpc, result) {
            self.inner.links.outbox.release_unsent(ticket);
            return Err(error);
        }
        Ok(ticket)
    }

    fn send_reply(
        &self,
        rpc: RpcToken,
        result: Result<v1::PromptResponse, ProtocolError>,
    ) -> AcpResult<()> {
        let reply = self
            .inner
            .replies
            .lock()
            .expect("replies")
            .remove(&rpc.raw());
        let Some(reply) = reply else {
            return Err(ProtocolError::internal("prompt reply was already sent"));
        };
        (reply.send)(result).map_err(|error| ProtocolError::internal(error.to_string()))
    }

    pub fn handle(&self) -> &Arc<SessionHandle> {
        &self.inner.handle
    }

    pub(crate) fn connection_id(&self) -> crate::transport::ConnectionId {
        self.inner.links.connection
    }

    pub(crate) fn history_epoch(&self) -> u64 {
        self.inner.history_epoch.load(Ordering::SeqCst)
    }

    pub(crate) fn arm_rewind_choice(&self, token: String, epoch: u64, indexes: Vec<u64>) {
        let generation = self.inner.rewind_generation.fetch_add(1, Ordering::Relaxed) + 1;
        *self.inner.rewind_choice.lock().expect("rewind") = Some(RewindChoice {
            token,
            epoch,
            indexes,
            generation,
        });
    }

    pub(crate) fn clear_rewind_choice(&self) {
        self.inner.rewind_choice.lock().expect("rewind").take();
    }

    /// Invalidate only the armed selection. A later menu gets a new generation.
    pub(crate) fn cancel_rewind_choice(&self) {
        if let Some(choice) = self.inner.rewind_choice.lock().expect("rewind").take() {
            self.inner
                .cancelled_rewinds
                .lock()
                .expect("cancelled rewinds")
                .push(choice.generation);
        }
    }

    pub(crate) fn rewind_generation_cancelled(&self, generation: u64) -> bool {
        self.inner
            .cancelled_rewinds
            .lock()
            .expect("cancelled rewinds")
            .contains(&generation)
    }

    pub(crate) fn rewind_candidates(&self) -> Vec<u64> {
        self.inner
            .rewind_choice
            .lock()
            .expect("rewind")
            .as_ref()
            .map(|choice| choice.indexes.clone())
            .unwrap_or_default()
    }

    pub(crate) fn arm_lifecycle_hold(&self) {
        self.inner.lifecycle_hold.store(true, Ordering::SeqCst);
    }

    pub(crate) fn clear_lifecycle_hold(&self) {
        self.inner.lifecycle_hold.store(false, Ordering::SeqCst);
    }

    pub(crate) fn lifecycle_hold(&self) -> bool {
        self.inner.lifecycle_hold.load(Ordering::SeqCst)
    }

    fn matches_unknown_skill_slash(blocks: &[serde_json::Value]) -> bool {
        let Some(text) = crate::commands::pure_text(blocks) else {
            return false;
        };
        matches!(
            shell::slash_commands::parse_input(&text),
            shell::slash_commands::ParsedInput::Slash(
                shell::slash_commands::SlashCommand::Unknown(raw)
            ) if raw.split_whitespace().next() != Some("/skill")
        )
    }

    fn intake(&self, blocks: &[serde_json::Value]) -> Intake {
        self.intake_with_skills(blocks, None)
    }

    fn intake_with_skills(
        &self,
        blocks: &[serde_json::Value],
        skills: Option<&[shell::SkillInfo]>,
    ) -> Intake {
        let Some(text) = crate::commands::pure_text(blocks) else {
            self.clear_rewind_choice();
            return Intake::Prompt;
        };
        // Drop the guard before clear. The if-let temporary would otherwise stay
        // borrowed for the body and deadlock this same mutex.
        let choice = self.inner.rewind_choice.lock().expect("rewind").clone();
        if let Some(choice) = choice {
            if let Some((token, index)) = crate::commands::parse_rewind_choice(&text) {
                let candidates = self.rewind_candidates();
                let epoch = choice.epoch;
                let generation = choice.generation;
                self.clear_rewind_choice();
                if token == choice.token
                    && candidates.contains(&index)
                    && epoch == self.history_epoch()
                    && !self.rewind_generation_cancelled(generation)
                {
                    return Intake::Rewind {
                        index,
                        epoch,
                        candidates,
                        generation,
                    };
                }
                return Intake::LocalText(format!(
                    "rewind selection {token} is not valid for this session"
                ));
            }
            self.clear_rewind_choice();
        }
        let fallback;
        let resolved = match skills {
            Some(list) => list,
            None => {
                fallback = self.inner.handle.skills_status();
                &fallback
            }
        };
        match crate::commands::resolve_line(&text, resolved) {
            crate::commands::LineKind::Prompt => Intake::Prompt,
            crate::commands::LineKind::Local(command) => {
                if matches!(
                    command,
                    shell::slash_commands::SlashCommand::Exit
                        | shell::slash_commands::SlashCommand::Delete
                ) {
                    self.arm_lifecycle_hold();
                }
                Intake::Command(command)
            }
            crate::commands::LineKind::Skill { name, args } => Intake::Skill { name, args },
        }
    }

    pub(crate) async fn apply_config(&self, id: &str, value: &str) -> AcpResult<crate::ConfigView> {
        let flavor = if self.inner.protocol_v2.load(Ordering::SeqCst) {
            crate::ProtocolFlavor::V2
        } else {
            crate::ProtocolFlavor::V1
        };
        let change = crate::ConfigView::change(id, value)?;
        let result = self
            .inner
            .handle
            .submit_config(change, CancellationToken::new())
            .await;
        let (snapshot, committed_error) = match result {
            Ok(snapshot) => (snapshot, None),
            Err(error) if error == shell::CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED => {
                let snapshot = self
                    .inner
                    .handle
                    .config_snapshot()
                    .await
                    .map_err(ProtocolError::internal)?;
                (snapshot, Some(error))
            }
            Err(error) => return Err(ProtocolError::invalid_params(error)),
        };
        if snapshot.active_turn.is_none() {
            let tickets = emit_config_once(&self.inner, &snapshot, flavor)?;
            self.inner.links.outbox.barrier(&tickets).await?;
        }
        if let Some(error) = committed_error {
            return Err(ProtocolError::internal(error));
        }
        Ok(crate::ConfigView::from_runtime(
            &snapshot,
            crate::ConfigCapabilities::default(),
        ))
    }

    pub(crate) async fn publish_commands(&self) -> AcpResult<WriteTicket> {
        let catalog = self.inner.handle.extensions().skills();
        let bytes = shell::slash_commands::command_catalog_bytes(
            shell::slash_commands::command_fields(catalog.skills(), None),
        );
        let _source = self
            .inner
            .links
            .content_budget
            .try_reserve(0, bytes)
            .map_err(|_| ProtocolError::internal("command catalog budget exhausted"))?;
        let count = shell::slash_commands::command_fields(catalog.skills(), None).count();
        let mut commands = Vec::with_capacity(count);
        commands.extend(
            shell::slash_commands::command_fields(catalog.skills(), None)
                .map(shell::slash_commands::AvailableCommand::from_fields),
        );
        let ticket = if self.inner.protocol_v2.load(Ordering::SeqCst) {
            let update = v2::SessionUpdate::AvailableCommandsUpdate(
                v2::AvailableCommandsUpdate::new(crate::commands::v2_catalog_commands(&commands)),
            );
            emit_v2(&self.inner, &self.inner.handle.session_id(), update)?
        } else {
            let update = v1::SessionUpdate::AvailableCommandsUpdate(
                v1::AvailableCommandsUpdate::new(crate::commands::v1_catalog_commands(&commands)),
            );
            self.emit(&v1::SessionId::new(self.inner.handle.session_id()), update)?
        };
        ticket.ok_or_else(|| ProtocolError::internal("command catalog was not written"))
    }

    pub(crate) async fn publish_session_info(&self) -> AcpResult<()> {
        let path = self.inner.handle.session_path();
        let title = chat::session_picker_title(&path);
        let updated_at = chat::session_activity_timestamp(&path);
        let record = crate::observability::SessionObservability::new().update_info(
            match title {
                Some(title) => crate::observability::InfoPatch::Set(title),
                None => crate::observability::InfoPatch::Clear,
            },
            crate::observability::InfoPatch::Set(updated_at),
        );
        let ticket = if self.inner.protocol_v2.load(Ordering::SeqCst) {
            let mut update = v2::SessionInfoUpdate::new();
            update = match &record.title {
                crate::observability::InfoPatch::Omit => update,
                crate::observability::InfoPatch::Clear => {
                    update.title(agent_client_protocol_schema::MaybeUndefined::Null)
                }
                crate::observability::InfoPatch::Set(title) => update.title(title.clone()),
            };
            update = match &record.updated_at {
                crate::observability::InfoPatch::Omit => update,
                crate::observability::InfoPatch::Clear => {
                    update.updated_at(agent_client_protocol_schema::MaybeUndefined::Null)
                }
                crate::observability::InfoPatch::Set(updated_at) => {
                    update.updated_at(updated_at.clone())
                }
            };
            emit_v2(
                &self.inner,
                &self.inner.handle.session_id(),
                v2::SessionUpdate::SessionInfoUpdate(update),
            )?
        } else {
            let mut update = v1::SessionInfoUpdate::new();
            update = match &record.title {
                crate::observability::InfoPatch::Omit => update,
                crate::observability::InfoPatch::Clear => {
                    update.title(agent_client_protocol_schema::MaybeUndefined::Null)
                }
                crate::observability::InfoPatch::Set(title) => update.title(title.clone()),
            };
            update = match &record.updated_at {
                crate::observability::InfoPatch::Omit => update,
                crate::observability::InfoPatch::Clear => {
                    update.updated_at(agent_client_protocol_schema::MaybeUndefined::Null)
                }
                crate::observability::InfoPatch::Set(updated_at) => {
                    update.updated_at(updated_at.clone())
                }
            };
            self.emit(
                &v1::SessionId::new(self.inner.handle.session_id()),
                v1::SessionUpdate::SessionInfoUpdate(update),
            )?
        };
        let Some(ticket) = ticket else {
            return Ok(());
        };
        self.inner.links.outbox.barrier(&[ticket]).await
    }

    pub(crate) async fn enqueue_follow_up(
        &self,
        text: String,
        route: shell::FollowUpRoute,
    ) -> AcpResult<()> {
        if matches!(
            route,
            shell::FollowUpRoute::Queue | shell::FollowUpRoute::DeferredQueue
        ) {
            return self.enqueue_after_barrier(text).await;
        }
        self.admit_follow_up(text, route).await
    }

    async fn prepare_follow_up(&self, text: &str) -> AcpResult<crate::content::PreparedPrompt> {
        let prompt_id = format!("q-{}", uuid_suffix());
        let store = ClientContentStore::open(self.inner.handle.session_path().as_path())
            .map_err(|_| ProtocolError::internal("client content store unavailable"))?;
        let blocks = vec![serde_json::json!({"type": "text", "text": text})];
        self.normalizer(prompt_id)
            .prepare(
                blocks.into_iter().map(WireContent::Unknown).collect(),
                &self.input_capabilities(),
                &store,
                CancellationToken::new(),
            )
            .await
    }

    fn register_turn_wait(
        &self,
        prompt_id: &str,
        queue_echo: bool,
    ) -> AcpResult<oneshot::Receiver<TurnDone>> {
        let (done_tx, done_rx) = oneshot::channel();
        let Some(pump) = self.inner.pump.lock().expect("event pump").clone() else {
            return Err(ProtocolError::internal("session event pump unavailable"));
        };
        pump.waiters.lock().expect("pump waiters").insert(
            prompt_id.to_string(),
            if queue_echo {
                TurnWaiter::QueueEcho(done_tx)
            } else {
                TurnWaiter::Standard(done_tx)
            },
        );
        Ok(done_rx)
    }

    async fn finish_waited_turn(
        &self,
        done_rx: oneshot::Receiver<TurnDone>,
        failure: &str,
        share: Option<&ForegroundShare>,
    ) -> AcpResult<()> {
        match done_rx.await {
            Ok(TurnDone::Finished(done)) => {
                if let Some(share) = share {
                    share.submitted(&done.tickets);
                }
                let barrier = self.inner.links.outbox.barrier(&done.tickets).await;
                let _ = done.ack.send(barrier.is_ok());
                barrier.map_err(|_| ProtocolError::internal(failure.to_string()))
            }
            _ => Err(ProtocolError::internal(failure.to_string())),
        }
    }

    /// Idle queue inserts a real sidecar, waits for that echo's write barrier, then starts sampling.
    /// Busy and the foreground slot cover the echo barrier itself, then the model turn until its events are written.
    async fn enqueue_after_barrier(&self, text: String) -> AcpResult<()> {
        let prepared = self.prepare_follow_up(&text).await?;
        let prompt_id = format!("q-{}", uuid_suffix());
        let run_id = format!("{prompt_id}-run");
        self.ensure_pump().await;
        let echo_done = self.register_turn_wait(&prompt_id, true)?;
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = outcome_rx.await;
        });
        self.inner.handle.send(SessionCommand::Prompt {
            prompt_id: prompt_id.clone(),
            text: prepared.text,
            image_spans: prepared.images,
            route: shell::FollowUpRoute::DeferredQueue,
            respond_to: outcome_tx,
            accepted_to: Some(accepted_tx),
            client_submission: Some(prepared.client_submission),
        });
        match accepted_rx.await {
            Ok(Ok(_)) => {}
            Ok(Err(PromptInsertError::NotInserted)) => {
                return Err(ProtocolError::invalid_request("prompt was not inserted"));
            }
            Ok(Err(rejection @ PromptInsertError::NotInsertedCleanupUnconfirmed)) => {
                return Err(ProtocolError::internal(rejection.to_string()));
            }
            Ok(Err(PromptInsertError::CommitUnknown)) | Err(_) => {
                let _ = self.inner.handle.seal_uncertain_receipt().await;
                (self.inner.links.close_connection)();
                return Err(ProtocolError::internal("prompt commit outcome is unknown"));
            }
        }
        let share = match self.share_foreground() {
            Ok(share) => share,
            Err(error) => {
                // Confirm the echo before dropping its waiter, or the pump faults the session.
                let _ = self
                    .finish_waited_turn(echo_done, "queue echo was not written", None)
                    .await;
                self.inner.handle.queue_remove(run_id);
                self.inner.handle.release_local(prompt_id, false);
                return Err(error);
            }
        };
        share.started.store(true, Ordering::SeqCst);
        if let Err(error) = self
            .finish_waited_turn(echo_done, "queue echo was not written", None)
            .await
        {
            share.hold_unfinished();
            self.inner.handle.queue_remove(run_id);
            self.inner.handle.release_local(prompt_id, false);
            return Err(error);
        }
        let run_done = match self.register_turn_wait(&run_id, false) {
            Ok(done) => done,
            Err(error) => {
                share.finish();
                self.inner.handle.queue_remove(run_id);
                self.inner.handle.release_local(prompt_id, false);
                return Err(error);
            }
        };
        let lease = TurnLease::hold(self.inner.owner.clone(), run_id, 0, {
            let handle = Arc::clone(&self.inner.handle);
            let release_id = format!("{prompt_id}-run");
            move || {
                handle.send(SessionCommand::ReleaseTurn {
                    prompt_id: release_id,
                })
            }
        });
        share.hold_lease(lease);
        self.inner.handle.release_local(prompt_id, true);
        if let Err(error) = self
            .finish_waited_turn(run_done, "queue model turn was not written", Some(&share))
            .await
        {
            share.hold_unfinished();
            return Err(error);
        }
        share.finish();
        Ok(())
    }

    async fn admit_follow_up(&self, text: String, route: shell::FollowUpRoute) -> AcpResult<()> {
        let prompt_id = format!("q-{}", uuid_suffix());
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = outcome_rx.await;
        });
        self.inner.handle.send(SessionCommand::Prompt {
            prompt_id,
            text,
            image_spans: Vec::new(),
            route,
            respond_to: outcome_tx,
            accepted_to: Some(accepted_tx),
            client_submission: None,
        });
        match accepted_rx.await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) => Err(ProtocolError::invalid_request("steer target is not active")),
            Err(_) => Err(ProtocolError::internal("steer admission closed")),
        }
    }

    async fn drive_local_v1(
        &self,
        rpc: RpcToken,
        prompt_id: String,
        input: LocalInput,
        intake: Intake,
        turn_cancel: CancellationToken,
    ) -> AcpResult<()> {
        let query = intake.is_context();
        match self
            .accept_local(rpc, &prompt_id, input, &turn_cancel, None)
            .await
        {
            LocalReceipt::Client(accepted) => {
                #[cfg(all(test, feature = "test-local-accepted"))]
                self.pause_local_accepted(rpc, accepted, &prompt_id).await;
                #[cfg(not(all(test, feature = "test-local-accepted")))]
                let _ = accepted;
            }
            LocalReceipt::Query(_) => {}
            LocalReceipt::Rejected(error) => {
                self.clear_lifecycle_hold();
                let reply = if error.code == ProtocolError::REQUEST_CANCELLED {
                    Ok(v1::PromptResponse::new(v1::StopReason::Cancelled))
                } else {
                    Err(error)
                };
                return self.finish(rpc, reply, None, Vec::new()).await;
            }
            LocalReceipt::CommitUnknown | LocalReceipt::Closed => {
                let _ = self.inner.handle.seal_uncertain_receipt().await;
                (self.inner.links.close_connection)();
                return Ok(());
            }
        }
        let mut events = match EventHold::take(&self.inner) {
            Ok(events) => events,
            Err(error) if query => {
                // The query already owns the actor hold even if its consumer closed.
                let _ = self
                    .admit_local_finish(prompt_id.clone(), String::new())
                    .await;
                self.inner.handle.release_local(prompt_id, false);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let executed = self
            .execute_local_intake(&prompt_id, intake, &turn_cancel)
            .await;
        let (text, deferred, mut failed) = match executed {
            Ok(result) => (result.text(), result.after_flush, None),
            Err(error) if query => (String::new(), None, Some(error)),
            Err(error) => (error.message.clone(), None, Some(error)),
        };
        let finish_result = self.admit_local_finish(prompt_id.clone(), text).await;
        #[cfg(all(test, feature = "test-local-accepted"))]
        if let Some(probe) = self
            .inner
            .v1_local_finished_probe
            .lock()
            .expect("local finish probe")
            .take()
        {
            let _ = probe.send(finish_result.is_ok());
        }
        let terminal_admitted = finish_result.is_ok();
        if let Err(error) = finish_result {
            failed = Some(error);
        }
        let mut stop_reason = v1::StopReason::EndTurn;
        let mut tickets = Vec::new();
        if terminal_admitted {
            loop {
                let Some(packet) = recv_event(&mut events).await else {
                    failed.get_or_insert_with(|| {
                        ProtocolError::internal("local terminal stream closed")
                    });
                    break;
                };
                let ended = matches!(&packet.event, SessionEvent::TurnEnded { prompt_id: id, .. } if id == &prompt_id);
                #[cfg(all(test, feature = "test-local-accepted"))]
                if ended {
                    if let Some(probe) = self
                        .inner
                        .v1_local_end_probe
                        .lock()
                        .expect("local end probe")
                        .as_ref()
                    {
                        probe.store(true, Ordering::SeqCst);
                    }
                }
                let result = protocol::with_content_workspace(
                    packet.workspace.clone(),
                    admit_root_envelope(&self.inner, packet),
                )
                .await;
                #[cfg(all(test, feature = "test-local-accepted"))]
                if result.is_ok()
                    && matches!(
                        &packet.event,
                        SessionEvent::HistoryPosition {
                            before_assistant_ordinal: 9001
                        }
                    )
                {
                    let mut probe = self
                        .inner
                        .v1_local_drained_probe
                        .lock()
                        .expect("local drain probe");
                    if let Some((remaining, _)) = probe.as_mut() {
                        *remaining -= 1;
                        if *remaining == 0 {
                            if let Some((_, signal)) = probe.take() {
                                let _ = signal.send(());
                            }
                        }
                    }
                }
                for ticket in &packet.writes {
                    if !tickets.contains(ticket) {
                        tickets.push(*ticket);
                    }
                }
                if let Err(error) = result {
                    consumer_fault(&self.inner, error.clone());
                    failed = Some(error);
                    break;
                }
                if ended {
                    if packet.root_rejected {
                        failed.get_or_insert_with(|| {
                            ProtocolError::internal("local terminal source was rejected")
                        });
                    } else if let SessionEvent::TurnEnded { outcome, .. } = &packet.event {
                        match outcome {
                            TurnOutcome::Error { message } => {
                                failed.get_or_insert_with(|| ProtocolError::internal(message));
                            }
                            TurnOutcome::Cancelled => {
                                stop_reason = v1::StopReason::Cancelled;
                                if failed.as_ref().is_some_and(|error| {
                                    error.code == ProtocolError::REQUEST_CANCELLED
                                }) {
                                    failed = None;
                                }
                            }
                            _ => {}
                        }
                    }
                    break;
                }
            }
        }
        let local_failed = failed.is_some() || stop_reason == v1::StopReason::Cancelled;
        let undelivered_terminal = failed.as_ref().is_some_and(compaction_terminal_undelivered);
        let response = self
            .finish(
                rpc,
                failed.map_or(Ok(v1::PromptResponse::new(stop_reason)), Err),
                Some(&mut events),
                tickets,
            )
            .await;
        if undelivered_terminal {
            (self.inner.links.close_connection)();
        }
        drop(events);
        if response.is_err() || local_failed {
            self.clear_lifecycle_hold();
            self.compensate_deferred(deferred).await;
            self.inner.handle.release_local(prompt_id, false);
            return response;
        }
        self.finish_deferred(prompt_id, deferred).await;
        response
    }

    async fn drive_local_v2(
        &self,
        rpc: RpcToken,
        share: ForegroundShare,
        message_id: String,
        input: LocalInput,
        intake: Intake,
        turn_cancel: CancellationToken,
    ) -> AcpResult<()> {
        self.ensure_pump().await;
        let (done_tx, done_rx) = oneshot::channel();
        self.inner
            .pump
            .lock()
            .expect("event pump")
            .as_ref()
            .expect("pump")
            .waiters
            .lock()
            .expect("pump waiters")
            .insert(message_id.clone(), TurnWaiter::Standard(done_tx));
        let query = intake.is_context();
        let mut reply_error = None;
        let mut echo = None;
        match self
            .accept_local(rpc, &message_id, input, &turn_cancel, Some(&share))
            .await
        {
            LocalReceipt::Client(accepted) => {
                #[cfg(all(test, feature = "test-local-accepted"))]
                let observation = accepted.clone();
                self.reply_v2(rpc, Ok(v2::PromptResponse::new(accepted.message_id)))?;
                #[cfg(all(test, feature = "test-local-accepted"))]
                self.pause_local_accepted(rpc, observation, &message_id)
                    .await;
            }
            LocalReceipt::Query(started) => {
                // No chat receipt exists. The live id is the one the actor echoed.
                reply_error = self
                    .reply_v2(rpc, Ok(v2::PromptResponse::new(message_id.clone())))
                    .err();
                echo = started;
            }
            LocalReceipt::Rejected(error) => {
                self.clear_lifecycle_hold();
                self.forget_waiter(&message_id);
                self.reply_v2(rpc, Err(error))?;
                share.finish();
                return Ok(());
            }
            LocalReceipt::CommitUnknown => {
                self.forget_waiter(&message_id);
                self.abandon_v2(rpc);
                (self.inner.links.close_connection)();
                share.hold_unfinished();
                return Ok(());
            }
            LocalReceipt::Closed => {
                self.forget_waiter(&message_id);
                self.reply_v2(rpc, Err(ProtocolError::internal("prompt receipt closed")))?;
                share.hold_unfinished();
                return Ok(());
            }
        }
        let executed = async {
            if let Some(error) = &reply_error {
                return Err(error.clone());
            }
            if let Some(echo) = echo {
                // Size the report only after the real echo and running update have
                // passed the translator and released their outbox reservations.
                let tickets = tokio::select! {
                    result = echo => result.map_err(|_| ProtocolError::internal("local echo closed"))?,
                    _ = self.inner.cancel.cancelled() => return Err(cancelled_error()),
                };
                self.inner.links.outbox.barrier(&tickets).await?;
            }
            self.execute_local_intake(&message_id, intake, &turn_cancel).await
        }.await;
        let (text, deferred, failed) = match executed {
            Ok(result) => (result.text(), result.after_flush, false),
            Err(error) if query => {
                self.query_failure(&message_id, error);
                (String::new(), None, true)
            }
            Err(error) => (error.message.clone(), None, true),
        };
        let undelivered_terminal = failed && text.contains(shell::COMPACTION_TERMINAL_UNDELIVERED);
        let written = match self.admit_local_finish(message_id.clone(), text).await {
            Ok(()) => self.confirm_local_v2_finish(&share, done_rx).await,
            Err(error) => {
                self.forget_waiter(&message_id);
                Err(error)
            }
        };
        let failed = match written {
            Ok(terminal_failed) => failed || terminal_failed,
            Err(error) => {
                self.clear_lifecycle_hold();
                self.compensate_deferred(deferred).await;
                self.inner.handle.release_local(message_id, false);
                share.hold_unfinished();
                return Err(error);
            }
        };
        if failed {
            if undelivered_terminal {
                (self.inner.links.close_connection)();
            }
            self.clear_lifecycle_hold();
            self.compensate_deferred(deferred).await;
            self.inner.handle.release_local(message_id, false);
            share.finish();
            return reply_error.map_or(Ok(()), Err);
        }
        self.finish_deferred(message_id, deferred).await;
        share.finish();
        Ok(())
    }

    async fn admit_local_finish(&self, prompt_id: String, text: String) -> AcpResult<()> {
        self.inner
            .handle
            .finish_local(prompt_id, text)
            .map_err(ProtocolError::internal)?
            .await
            .map_err(|_| ProtocolError::internal("local finish acknowledgement closed"))?
            .map_err(ProtocolError::internal)
    }

    async fn execute_local_intake(
        &self,
        prompt_id: &str,
        intake: Intake,
        cancelled: &CancellationToken,
    ) -> AcpResult<crate::commands::CommandResult> {
        if cancelled.is_cancelled() {
            return Ok(crate::commands::literal(String::new()));
        }
        self.execute_intake(prompt_id, intake).await
    }

    #[cfg(all(test, feature = "test-local-accepted"))]
    async fn pause_local_accepted(
        &self,
        rpc: RpcToken,
        accepted: chat::PromptAccepted,
        prompt_id: &str,
    ) {
        let gate = {
            let mut slot = self
                .inner
                .local_accepted_gate
                .lock()
                .expect("local accepted gate");
            if slot
                .as_ref()
                .is_some_and(|gate| gate.rpc.is_none_or(|target| target == rpc))
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.arrived.send((rpc, accepted, prompt_id.to_owned()));
            let _ = gate.resume.await;
            gate.continued.store(true, Ordering::SeqCst);
        }
    }

    async fn confirm_local_v2_finish(
        &self,
        share: &ForegroundShare,
        done_rx: oneshot::Receiver<TurnDone>,
    ) -> AcpResult<bool> {
        match done_rx.await {
            Ok(TurnDone::Finished(done)) => {
                share.submitted(&done.tickets);
                let barrier = self.inner.links.outbox.barrier(&done.tickets).await;
                let _ = done.ack.send(barrier.is_ok());
                barrier.map(|()| done.terminal_failed)
            }
            _ => Err(ProtocolError::internal(
                "local command terminal was not written",
            )),
        }
    }

    async fn execute_intake(
        &self,
        prompt_id: &str,
        intake: Intake,
    ) -> AcpResult<crate::commands::CommandResult> {
        let executor =
            crate::commands::CommandExecutor::new(std::sync::Arc::new(self.command_lifecycle()));
        match intake {
            Intake::Command(command) => {
                executor
                    .execute_command_with_prompt(command, self, Some(prompt_id))
                    .await
            }
            Intake::Rewind {
                index,
                epoch,
                candidates,
                generation,
            } => {
                executor
                    .rewind_to(self, index, epoch, &candidates, generation)
                    .await
            }
            Intake::LocalText(text) => Ok(crate::commands::literal(text)),
            Intake::Prompt | Intake::Skill { .. } => {
                Err(ProtocolError::internal("local intake was a model prompt"))
            }
        }
    }

    fn command_lifecycle(&self) -> crate::SessionLifecycleService {
        self.inner
            .service
            .lock()
            .expect("service")
            .as_ref()
            .and_then(|link| link.upgrade())
            .expect("session lifecycle")
    }

    fn publish_diagnostic(&self, text: &str) {
        let session_id = self.inner.handle.session_id();
        if self.inner.protocol_v2.load(Ordering::SeqCst) {
            let update = v2::SessionUpdate::Notice(v2::Notice::new(
                v2::NoticeSeverity::Error,
                text.to_string(),
            ));
            let _ = emit_v2(&self.inner, &session_id, update);
        } else {
            let update = v1::SessionUpdate::Notice(v1::Notice::new(
                v1::NoticeSeverity::Error,
                text.to_string(),
            ));
            let _ = self.emit(&v1::SessionId::new(session_id), update);
        }
    }

    async fn finish_deferred(
        &self,
        prompt_id: String,
        deferred: Option<crate::commands::DeferredCommandAction>,
    ) {
        let lifecycle = self.command_lifecycle();
        match deferred {
            Some(crate::commands::DeferredCommandAction::Close) => {
                match lifecycle.close(&self.inner.handle.session_id()).await {
                    Ok(_) => self.inner.handle.release_local(prompt_id, false),
                    Err(error) => {
                        self.publish_diagnostic(&format!("close failed: {error}"));
                        self.clear_lifecycle_hold();
                        self.inner.handle.release_local(prompt_id, false);
                    }
                }
            }
            Some(crate::commands::DeferredCommandAction::Delete) => {
                match lifecycle.delete(&self.inner.handle.session_id()).await {
                    Ok(_) => self.inner.handle.release_local(prompt_id, false),
                    Err(error) => {
                        self.publish_diagnostic(&format!("delete failed: {error}"));
                        self.clear_lifecycle_hold();
                        self.inner.handle.release_local(prompt_id, false);
                    }
                }
            }
            Some(crate::commands::DeferredCommandAction::Enqueue { text }) => {
                if let Err(error) = self
                    .enqueue_follow_up(text, shell::FollowUpRoute::Queue)
                    .await
                {
                    self.publish_diagnostic(&format!("queue failed: {error}"));
                }
                self.inner.handle.release_local(prompt_id, false);
            }
            Some(crate::commands::DeferredCommandAction::ActivateNotifications { setup }) => {
                let id = setup.session.handle.session_id();
                if let Some(cell) = lifecycle.session(&id) {
                    cell.activate_live();
                    let _ = cell.publish_commands().await;
                }
                drop(setup);
                self.inner.handle.release_local(prompt_id, true);
            }
            None => self.inner.handle.release_local(prompt_id, true),
        }
    }

    async fn compensate_deferred(&self, deferred: Option<crate::commands::DeferredCommandAction>) {
        if let Some(crate::commands::DeferredCommandAction::ActivateNotifications { setup }) =
            deferred
        {
            let id = setup.session.handle.session_id();
            drop(setup);
            let _ = self.command_lifecycle().close(&id).await;
        }
    }
}

fn uuid_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Exact source responsibility. Source equality alone never identifies a packet.
#[derive(Clone, Default)]
struct RootBinding {
    token: Option<EventWriteToken>,
    source: Option<Arc<shell::PresentationSource>>,
}
impl RootBinding {
    fn matches(&self, other: &Self) -> bool {
        self.token == other.token
            && match (&self.source, &other.source) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}
struct PendingSummary {
    id: String,
    source: Option<Arc<shell::PresentationSource>>,
    text: PaidBuffer<String>,
}
// A background tool can outlive the foreground turn that launched it. The
// association is funded before it is published and holds only weak sources:
// the actual sender or a queued event, not this index, keeps a source alive.
struct BackgroundOutputSource {
    call_id: String,
    start: Weak<shell::PresentationSource>,
    finish: Weak<shell::PresentationSource>,
    before_assistant: u64,
    next: Option<Box<BackgroundOutputSource>>,
    _funding: protocol::ContentReservation,
}

pub(crate) fn background_source_storage_bytes(call_id_len: usize) -> usize {
    std::mem::size_of::<BackgroundOutputSource>()
        .saturating_add(call_id_len)
        // Weak pointers keep Arc headers alive after strong sources retire.
        .saturating_add(
            2 * (std::mem::size_of::<shell::PresentationSource>()
                + 2 * std::mem::size_of::<usize>()),
        )
}

#[derive(Default)]
struct RootSourceCursor {
    /// The accepted start is also the source of its prepaid completion, even
    /// when compaction advances the epoch of later displays in this turn.
    started: Option<Arc<shell::PresentationSource>>,
    started_background_wake: bool,
    current: Option<Arc<shell::PresentationSource>>,
    closed: bool,
    boundary: Option<RootBinding>,
    background: Option<Box<BackgroundOutputSource>>,
}
impl Drop for RootSourceCursor {
    fn drop(&mut self) {
        while let Some(mut entry) = self.background.take() {
            self.background = entry.next.take();
        }
    }
}

fn same_root_operation(a: &shell::PresentationSource, b: &shell::PresentationSource) -> bool {
    a.generation() == b.generation() && a.display_source().owner == b.display_source().owner
}
fn root_turn_start(event: &SessionEvent) -> Option<&str> {
    match event {
        SessionEvent::PromptStarted { prompt_id, .. }
        | SessionEvent::BackgroundWakeStarted {
            turn_id: prompt_id, ..
        } => Some(prompt_id),
        _ => None,
    }
}
fn root_global_event(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::ConfigCommitted { .. }
            | SessionEvent::CommandsChanged { .. }
            | SessionEvent::HistoryPosition { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::PromptCompletedBeforeStart { .. }
            | SessionEvent::TurnPreparing { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. }
            | SessionEvent::CompactionStarted { .. }
            | SessionEvent::CompactionSummary { .. }
            | SessionEvent::CompactionFinished { .. }
            | SessionEvent::CompactionCompleted { .. }
            | SessionEvent::ExtensionOperationUpdated { .. }
            | SessionEvent::McpServersUpdated { .. }
            | SessionEvent::AgentMessageReceived {
                is_result: true,
                background_tasks: Some(_),
                ..
            }
            | SessionEvent::Notice { .. }
            | SessionEvent::Error { .. }
            | SessionEvent::ImagesOmitted
            | SessionEvent::ModelWindows { .. }
            | SessionEvent::Usage { .. }
    )
}
impl RootSourceCursor {
    fn owns_background_wake(&self, source: Option<&shell::PresentationSource>) -> bool {
        self.started_background_wake
            && self
                .started
                .as_deref()
                .zip(source)
                .is_some_and(|(started, source)| same_root_operation(started, source))
    }

    fn prune_background(&mut self) {
        let mut slot = &mut self.background;
        while slot.is_some() {
            let expired = slot.as_ref().is_some_and(|entry| {
                entry.start.strong_count() == 0 && entry.finish.strong_count() == 0
            });
            if expired {
                *slot = slot.as_mut().expect("checked background entry").next.take();
            } else {
                slot = &mut slot.as_mut().expect("checked background entry").next;
            }
        }
    }

    fn background_before(
        &self,
        source: &shell::PresentationSource,
        event: &SessionEvent,
    ) -> Option<u64> {
        let call_id = match event {
            SessionEvent::ToolOutputDelta { call_id, .. }
            | SessionEvent::ToolOutputBytes { call_id, .. } => call_id,
            _ => return None,
        };
        let mut entry = self.background.as_deref();
        while let Some(row) = entry {
            if row.call_id == *call_id
                && [row.start.upgrade(), row.finish.upgrade()]
                    .iter()
                    .flatten()
                    .any(|accepted| same_root_operation(accepted, source))
            {
                return Some(row.before_assistant);
            }
            entry = row.next.as_deref();
        }
        None
    }

    fn can_accept(
        &self,
        native: &str,
        source: &shell::PresentationSource,
        event: &SessionEvent,
    ) -> bool {
        let dto = source.display_source();
        if dto.owner.session_id != native || dto.owner.executor_id.as_deref() != Some(native) {
            return false;
        }
        match event {
            SessionEvent::DisplayStarted {
                source: embedded, ..
            } if embedded != dto => return false,
            SessionEvent::CompactionStarted {
                source: embedded,
                epoch,
                ..
            } if embedded != dto || *epoch != dto.history_epoch => return false,
            SessionEvent::CompactionSummary { epoch, .. }
            | SessionEvent::CompactionFinished { epoch, .. }
                if *epoch != dto.history_epoch =>
            {
                return false;
            }
            _ => {}
        }
        let turn = dto.owner.turn_id.as_deref().filter(|turn| !turn.is_empty());
        if matches!(event, SessionEvent::Stopped { prompt_id, .. } if turn != Some(prompt_id.as_str()))
        {
            return false;
        }
        if let SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } = event {
            // This accepted prompt has no running generation; settling it must
            // neither close nor replace the running foreground.
            return turn == Some(prompt_id.as_str());
        }
        if let Some(prompt_id) = root_turn_start(event) {
            return turn == Some(prompt_id)
                && source.generation() != 0
                && self.current.as_ref().is_none_or(|previous| {
                    source.generation() > previous.generation()
                        && dto.history_epoch >= previous.display_source().history_epoch
                });
        }
        if self.background_before(source, event).is_some() {
            return true;
        }
        let Some(previous) = self.current.as_ref() else {
            return turn.is_none() && root_global_event(event);
        };
        if turn.is_none() {
            return root_global_event(event)
                && dto.history_epoch >= previous.display_source().history_epoch
                && source.generation() >= previous.generation();
        }
        if !same_root_operation(previous, source) {
            return false;
        }
        if let SessionEvent::TurnEnded { prompt_id, .. } = event {
            return !self.closed
                && turn == Some(prompt_id.as_str())
                && self.started.as_ref().is_some_and(|start| {
                    start.display_source() == dto && start.generation() == source.generation()
                });
        }
        let after_close = matches!(
            event,
            SessionEvent::ConfigCommitted { .. }
                | SessionEvent::CommandsChanged { .. }
                | SessionEvent::PromptQueued { .. }
                | SessionEvent::PromptQueueState { .. }
                | SessionEvent::PromptSteered { .. }
                | SessionEvent::TurnPreparing { .. }
                | SessionEvent::ExtensionOperationUpdated { .. }
                | SessionEvent::McpServersUpdated { .. }
                | SessionEvent::ModelWindows { .. }
                | SessionEvent::Usage { .. }
                | SessionEvent::AgentMessageReceived {
                    is_result: true,
                    background_tasks: Some(_),
                    ..
                }
                | SessionEvent::Notice { .. }
                | SessionEvent::Error { .. }
        );
        (!self.closed || after_close)
            && dto.history_epoch >= previous.display_source().history_epoch
    }
    fn commit(&mut self, binding: &RootBinding, event: &SessionEvent) {
        let Some(source) = binding.source.as_ref() else {
            return;
        };
        match event {
            _ if root_turn_start(event).is_some() => {
                self.started = Some(source.clone());
                self.started_background_wake =
                    matches!(event, SessionEvent::BackgroundWakeStarted { .. });
                self.current = Some(source.clone());
                self.closed = false;
            }
            SessionEvent::TurnEnded { .. } => self.closed = true,
            SessionEvent::PromptCompletedBeforeStart { .. } => {}
            _ if self.current.as_ref().is_some_and(|current| {
                same_root_operation(current, source)
                    && source.display_source().history_epoch
                        >= current.display_source().history_epoch
            }) =>
            {
                self.current = Some(source.clone());
            }
            _ => {}
        }
        if self
            .boundary
            .as_ref()
            .is_some_and(|pending| pending.matches(binding))
        {
            self.boundary = None;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteUsageKind {
    None,
    Window,
    Usage,
    PreparedWindowV1,
    PreparedWindowV2,
    PreparedUsageV1,
    PreparedUsageV2,
    PreparedOrdinaryV1,
    PreparedOrdinaryV2,
}

struct RootPrepared {
    rows: VecDeque<RootUpdate>,
    terminal_refs: Vec<tools::TerminalReferenceAck>,
}

struct DequeuedEvent {
    event: SessionEvent,
    route_usage_kind: RouteUsageKind,
    token: Option<EventWriteToken>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    presentation: Option<Arc<shell::EventPresentation>>,
    source: Option<Arc<shell::PresentationSource>>,
    /// Exact admitted prefix, owned here across cancellation of close.
    writes: Vec<WriteTicket>,
    admitted: bool,
    root_prepared: bool,
    root_history_prepared: bool,
    // Usage updates do not create journal rows. For a tagged route-usage
    // packet, this slot instead retains the sampled context window until
    // that packet commits; all other packets retain the history ordinal.
    root_before_assistant: u64,
    root_neutral_prepared: bool,
    root_checked: bool,
    root_rejected: bool,
    root_updates: Option<PaidBuffer<Box<RootPrepared>>>,
    root_translation_error: Option<ProtocolError>,
    background_registration: Option<Box<BackgroundOutputSource>>,
    root_idle: bool,
}

#[cfg(test)]
mod packet_layout_check {
    use super::*;

    #[allow(dead_code)]
    struct PreviousDequeuedEvent {
        event: SessionEvent,
        token: Option<EventWriteToken>,
        workspace: Option<Arc<protocol::ContentWorkspace>>,
        presentation: Option<Arc<shell::EventPresentation>>,
        source: Option<Arc<shell::PresentationSource>>,
        writes: Vec<WriteTicket>,
        admitted: bool,
        root_prepared: bool,
        root_history_prepared: bool,
        root_before_assistant: u64,
        root_neutral_prepared: bool,
        root_checked: bool,
        root_rejected: bool,
        root_updates: Option<PaidBuffer<VecDeque<RootUpdate>>>,
        root_translation_error: Option<ProtocolError>,
        background_registration: Option<Box<BackgroundOutputSource>>,
        root_idle: bool,
    }

    #[test]
    fn route_usage_packet_layout() {
        assert!(
            std::mem::size_of::<DequeuedEvent>() <= std::mem::size_of::<PreviousDequeuedEvent>()
        );
        assert!(
            std::mem::align_of::<DequeuedEvent>() <= std::mem::align_of::<PreviousDequeuedEvent>()
        );
    }

    #[test]
    fn route_usage_origin_survives_packet_preparation() {
        for window in [0, u64::MAX] {
            for v2 in [false, true] {
                let mut packet = DequeuedEvent::new(
                    shell::CacheUsageSnapshot::default().event(13),
                    None,
                    None,
                    None,
                    None,
                );
                let origin = shell::session::RouteUsageOrigin::Usage {
                    context_window: window,
                };
                packet.set_usage_origin(Some(origin));
                packet.mark_usage_prepared(v2);
                assert_eq!(packet.usage_origin(), Some(origin));
                assert_eq!(packet.prepared_usage_is_v2(), Some(v2));
            }
        }
    }
}
impl DequeuedEvent {
    fn completed_background_wake(&self, inner: &SessionInner) -> Option<(&str, &TurnOutcome)> {
        let SessionEvent::TurnEnded {
            prompt_id, outcome, ..
        } = &self.event
        else {
            return None;
        };
        if self.root_rejected {
            return None;
        }
        let cursor = inner.root_cursor.lock().expect("root source cursor");
        (cursor.closed && cursor.owns_background_wake(self.source.as_deref()))
            .then_some((prompt_id.as_str(), outcome))
    }

    fn new(
        event: SessionEvent,
        token: Option<EventWriteToken>,
        workspace: Option<Arc<protocol::ContentWorkspace>>,
        presentation: Option<Arc<shell::EventPresentation>>,
        source: Option<Arc<shell::PresentationSource>>,
    ) -> Self {
        Self {
            event,
            route_usage_kind: RouteUsageKind::None,
            token,
            workspace,
            presentation,
            source,
            writes: Vec::new(),
            admitted: false,
            root_prepared: false,
            root_history_prepared: false,
            root_before_assistant: 0,
            root_neutral_prepared: false,
            root_checked: false,
            root_rejected: false,
            root_updates: None,
            root_translation_error: None,
            background_registration: None,
            root_idle: false,
        }
    }

    fn from_receiver(event: SessionEvent, rx: &SessionEventReceiver) -> Self {
        let token = rx.last_write_token();
        let mut packet = Self::new(
            event,
            token,
            rx.processing_workspace(token),
            rx.processing_presentation(token),
            rx.processing_source(token),
        );
        packet.set_usage_origin(rx.last_usage_origin());
        packet
    }

    fn set_usage_origin(&mut self, origin: Option<shell::session::RouteUsageOrigin>) {
        self.route_usage_kind = match origin {
            None => RouteUsageKind::None,
            Some(shell::session::RouteUsageOrigin::Window) => RouteUsageKind::Window,
            Some(shell::session::RouteUsageOrigin::Usage { context_window }) => {
                self.root_before_assistant = context_window;
                RouteUsageKind::Usage
            }
        };
    }

    fn usage_origin(&self) -> Option<shell::session::RouteUsageOrigin> {
        match self.route_usage_kind {
            RouteUsageKind::None
            | RouteUsageKind::PreparedOrdinaryV1
            | RouteUsageKind::PreparedOrdinaryV2 => None,
            RouteUsageKind::Window
            | RouteUsageKind::PreparedWindowV1
            | RouteUsageKind::PreparedWindowV2 => Some(shell::session::RouteUsageOrigin::Window),
            RouteUsageKind::Usage
            | RouteUsageKind::PreparedUsageV1
            | RouteUsageKind::PreparedUsageV2 => Some(shell::session::RouteUsageOrigin::Usage {
                context_window: self.root_before_assistant,
            }),
        }
    }

    fn route_usage_is_sample(&self) -> bool {
        matches!(
            self.route_usage_kind,
            RouteUsageKind::Usage
                | RouteUsageKind::PreparedUsageV1
                | RouteUsageKind::PreparedUsageV2
        )
    }

    fn mark_usage_prepared(&mut self, v2: bool) {
        self.route_usage_kind = match (self.route_usage_kind, v2) {
            (RouteUsageKind::None, false) => RouteUsageKind::PreparedOrdinaryV1,
            (RouteUsageKind::None, true) => RouteUsageKind::PreparedOrdinaryV2,
            (RouteUsageKind::Window, false) => RouteUsageKind::PreparedWindowV1,
            (RouteUsageKind::Window, true) => RouteUsageKind::PreparedWindowV2,
            (RouteUsageKind::Usage, false) => RouteUsageKind::PreparedUsageV1,
            (RouteUsageKind::Usage, true) => RouteUsageKind::PreparedUsageV2,
            _ => unreachable!("usage prepared once"),
        };
    }

    fn prepared_usage_is_v2(&self) -> Option<bool> {
        match self.route_usage_kind {
            RouteUsageKind::PreparedWindowV1
            | RouteUsageKind::PreparedUsageV1
            | RouteUsageKind::PreparedOrdinaryV1 => Some(false),
            RouteUsageKind::PreparedWindowV2
            | RouteUsageKind::PreparedUsageV2
            | RouteUsageKind::PreparedOrdinaryV2 => Some(true),
            _ => None,
        }
    }
}

#[derive(Default)]
struct V1Active {
    slot: Mutex<V1ActiveSlot>,
    changed: Notify,
}

impl V1Active {
    fn lock(&self) -> std::sync::MutexGuard<'_, V1ActiveSlot> {
        self.slot.lock().expect("v1 active")
    }
}

#[derive(Default)]
struct V1ActiveSlot {
    sender: Option<mpsc::UnboundedSender<DequeuedEvent>>,
    // Includes a reserved Drop until publication, then every handoff until splice.
    pending_handoffs: usize,
}

impl V1ActiveSlot {
    fn can_stop(&self) -> bool {
        self.sender.is_none() && self.pending_handoffs == 0
    }
}

fn seal_v1_pump_if_idle(inner: &SessionInner) -> bool {
    // EventHold::take uses the same active → command sender lock order.
    let active = inner.v1_active.lock();
    if !active.can_stop() {
        return false;
    }
    inner.v1_pump_tx.lock().expect("v1 pump").take();
    true
}

struct EventHold<'a> {
    slot: &'a V1Active,
    rx: Option<mpsc::UnboundedReceiver<DequeuedEvent>>,
    pump: Option<mpsc::UnboundedSender<V1PumpCommand>>,
    reads: Vec<EventWriteToken>,
    packets: Vec<DequeuedEvent>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    source: Option<Arc<shell::PresentationSource>>,
    failed: Option<Vec<WriteTicket>>,
    detached: bool,
}

enum V1PumpCommand {
    Finished {
        tokens: Vec<EventWriteToken>,
        done: Option<oneshot::Sender<()>>,
    },
    Returned(Vec<DequeuedEvent>),
    Detach {
        rx: mpsc::UnboundedReceiver<DequeuedEvent>,
        done: oneshot::Sender<()>,
        #[cfg(test)]
        probe: Option<receipt_owner_tests::V1DetachAckProbe>,
    },
    /// Already admitted tickets and the original envelopes the pump must
    /// reclaim before retaining the failed consumer.
    Unconfirmed {
        tickets: Vec<WriteTicket>,
        pending: Vec<DequeuedEvent>,
    },
}

impl<'a> EventHold<'a> {
    fn take(inner: &'a SessionInner) -> AcpResult<Self> {
        let mut active = inner.v1_active.lock();
        if active.sender.is_some() {
            return Err(ProtocolError::invalid_request(
                "session event turn already active",
            ));
        }
        let pump = inner
            .v1_pump_tx
            .lock()
            .expect("v1 pump")
            .clone()
            .ok_or_else(|| ProtocolError::internal("session consumer unavailable"))?;
        let (tx, rx) = mpsc::unbounded_channel();
        active.sender = Some(tx);
        Ok(Self {
            slot: &inner.v1_active,
            rx: Some(rx),
            pump: Some(pump),
            reads: Vec::new(),
            packets: Vec::new(),
            workspace: None,
            source: None,
            failed: None,
            detached: false,
        })
    }

    fn finish_all(&mut self) {
        self.packets.clear();
        if let Some(pump) = &self.pump {
            let _ = pump.send(V1PumpCommand::Finished {
                tokens: std::mem::take(&mut self.reads),
                done: None,
            });
        }
    }

    async fn finish_all_confirmed(&mut self) -> AcpResult<()> {
        self.packets.clear();
        let pump = self
            .pump
            .as_ref()
            .ok_or_else(|| ProtocolError::internal("event consumer unavailable"))?;
        let (done, received) = oneshot::channel();
        let command = V1PumpCommand::Finished {
            tokens: std::mem::take(&mut self.reads),
            done: Some(done),
        };
        if let Err(error) = pump.send(command) {
            if let V1PumpCommand::Finished { tokens, .. } = error.0 {
                self.reads = tokens;
            }
            return Err(ProtocolError::internal("event consumer unavailable"));
        }
        received
            .await
            .map_err(|_| ProtocolError::internal("event release was not confirmed"))
    }

    async fn detach_after_written(
        &mut self,
        #[cfg(test)] probe: Option<receipt_owner_tests::V1DetachHandoffProbe>,
    ) -> AcpResult<()> {
        let Some(rx) = self.rx.take() else {
            return Ok(());
        };
        let Some(pump) = self.pump.take() else {
            self.rx = Some(rx);
            return Err(ProtocolError::internal("event consumer unavailable"));
        };
        let (done, confirmed) = oneshot::channel();
        #[cfg(test)]
        let unread;
        #[cfg(test)]
        let (committed, probe) = match probe {
            Some(probe) => (Some(probe.committed), Some(probe.ack)),
            None => (None, None),
        };
        let sent = {
            let mut active = self.slot.lock();
            #[cfg(test)]
            {
                unread = rx.len();
            }
            let sent = pump.send(V1PumpCommand::Detach {
                rx,
                done,
                #[cfg(test)]
                probe,
            });
            if sent.is_ok() {
                active.sender.take();
                active.pending_handoffs += 1;
            }
            sent
        };
        if let Err(error) = sent {
            if let V1PumpCommand::Detach { rx, .. } = error.0 {
                self.rx = Some(rx);
            }
            self.pump = Some(pump);
            return Err(ProtocolError::internal("event consumer unavailable"));
        }
        self.detached = true;
        drop(pump);
        #[cfg(test)]
        if let Some(committed) = committed {
            let _ = committed.send(unread);
        }
        confirmed
            .await
            .map_err(|_| ProtocolError::internal("event consumer handoff unconfirmed"))
    }

    fn unconfirmed(&mut self, tickets: Vec<WriteTicket>) {
        // Tokens remain charged in the pump's receiver; dropping this consumer
        // is not a write receipt. The unread envelopes ride the same command
        // so a failure exit cannot observe the tickets without them.
        self.reads.clear();
        self.failed = Some(tickets);
    }
}

impl Drop for EventHold<'_> {
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        let reserved = {
            let mut active = self.slot.lock();
            active.sender.take();
            // Active sends finish under this gate. The count prevents later
            // dispatch while the old receiver is drained outside the lock.
            let reserved = self.failed.is_some()
                || !self.packets.is_empty()
                || self.rx.as_ref().is_some_and(|rx| !rx.is_empty());
            if reserved {
                active.pending_handoffs += 1;
            }
            reserved
        };
        if !reserved {
            // One permit wakes a select whose stop branch had been disabled.
            self.slot.changed.notify_one();
            return;
        }
        let mut pending = std::mem::take(&mut self.packets);
        if let Some(mut rx) = self.rx.take() {
            while let Ok(event) = rx.try_recv() {
                pending.push(event);
            }
        }
        let command = match self.failed.take() {
            Some(tickets) => V1PumpCommand::Unconfirmed { tickets, pending },
            None => V1PumpCommand::Returned(pending),
        };
        if self
            .pump
            .as_ref()
            .is_none_or(|pump| pump.send(command).is_err())
        {
            self.slot.lock().pending_handoffs -= 1;
            self.slot.changed.notify_one();
        }
    }
}

#[derive(Default)]
struct V2Foreground {
    slot: Option<SlotGuard>,
    inflight: usize,
}

#[cfg(test)]
#[path = "session_receipt_tests.rs"]
pub(crate) mod receipt_owner_tests;

struct ForegroundShare {
    inner: Arc<SessionInner>,
    service: crate::session_lifecycle::ServiceLink,
    rpc: RpcToken,
    started: AtomicBool,
    expects_response: bool,
}

pub(crate) struct ForegroundOwner {
    inner: Arc<SessionInner>,
}

impl ForegroundShare {
    /// The actual share is already held by LifecycleInner, even if this handle drops.
    fn hold_unfinished(self) {}

    fn hold_lease(&self, lease: TurnLease) {
        self.started.store(true, Ordering::SeqCst);
        if let Some(service) = self.service.upgrade() {
            service.retain_receipt(
                self.rpc,
                &self.inner.handle.session_id(),
                crate::session_lifecycle::ReceiptOwner::lease(lease),
            );
        }
    }

    fn submitted(&self, tickets: &[WriteTicket]) {
        if let Some(service) = self.service.upgrade() {
            service.submit_receipt(self.rpc, tickets.to_vec());
        }
    }

    fn finish(self) {
        if let Some(service) = self.service.upgrade() {
            service.finish_ready_receipt(self.rpc);
        }
    }
}

impl Drop for ForegroundShare {
    fn drop(&mut self) {
        if let Some(service) = self.service.upgrade() {
            if self.started.load(Ordering::SeqCst) || self.expects_response {
                service.finish_receipt_operation(self.rpc);
            } else {
                service.finish_unstarted_receipt(self.rpc);
            }
        }
    }
}

impl Drop for ForegroundOwner {
    fn drop(&mut self) {
        let mut gate = self.inner.v2_foreground.lock().expect("v2 foreground");
        gate.inflight = gate.inflight.saturating_sub(1);
        if gate.inflight == 0 {
            gate.slot.take();
            self.inner.busy.store(false, Ordering::SeqCst);
        }
    }
}

struct SlotGuard {
    turns: Arc<TurnSlots>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.turns.release();
    }
}

fn cancelled_error() -> ProtocolError {
    ProtocolError::new(ProtocolError::REQUEST_CANCELLED, "cancelled")
}

fn take_waiter(inner: &SessionInner, prompt_id: &str) -> Option<oneshot::Sender<TurnDone>> {
    inner
        .pump
        .lock()
        .expect("event pump")
        .as_ref()
        .and_then(|pump| pump.waiters.lock().expect("pump waiters").remove(prompt_id))
        .map(TurnWaiter::into_sender)
}

fn merge_tickets(slot: &mut Option<Vec<WriteTicket>>, tickets: Vec<WriteTicket>) {
    slot.get_or_insert_with(Vec::new).extend(tickets);
}

/// The root consumer can confirm an earlier physically written prefix while
/// the single pump awaits a later child event. Service only completion commands
/// here; all other commands retain their exact FIFO position for the main loop.
async fn service_v1_finished_while<F: std::future::Future>(
    future: F,
    commands: &mut mpsc::UnboundedReceiver<V1PumpCommand>,
    rx: &mut SessionEventReceiver,
    deferred: &mut Option<V1PumpCommand>,
    can_confirm: bool,
) -> F::Output {
    tokio::pin!(future);
    let mut command_open = true;
    loop {
        tokio::select! {
            biased;
            output = &mut future => return output,
            command = commands.recv(), if command_open && deferred.is_none() => match command {
                Some(V1PumpCommand::Finished { tokens, done }) => {
                    if can_confirm {
                        for token in tokens { rx.finish_write_token(token); }
                        if let Some(done) = done { let _ = done.send(()); }
                    }
                }
                Some(other) => *deferred = Some(other),
                None => command_open = false,
            },
        }
    }
}

fn finish_v1_handoff(
    inner: &SessionInner,
    returned: &mut VecDeque<DequeuedEvent>,
    tail_len: usize,
) {
    // The newly appended prefix precedes both the selected packet and old tail.
    returned.rotate_left(tail_len);
    inner.v1_active.lock().pending_handoffs -= 1;
}

async fn handle_v1_pump_command(
    inner: &SessionInner,
    command: V1PumpCommand,
    rx: &mut SessionEventReceiver,
    unconfirmed: &mut Option<Vec<WriteTicket>>,
    returned: &mut VecDeque<DequeuedEvent>,
) -> bool {
    match command {
        V1PumpCommand::Finished { tokens, done } => {
            if unconfirmed.is_none() {
                for token in tokens {
                    rx.finish_write_token(token);
                }
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            false
        }
        V1PumpCommand::Unconfirmed { tickets, pending } => {
            merge_tickets(unconfirmed, tickets);
            let tail_len = returned.len();
            returned.extend(pending);
            finish_v1_handoff(inner, returned, tail_len);
            true
        }
        V1PumpCommand::Returned(events) => {
            let tail_len = returned.len();
            returned.extend(events);
            finish_v1_handoff(inner, returned, tail_len);
            false
        }
        V1PumpCommand::Detach {
            rx: mut detached_rx,
            done,
            #[cfg(test)]
            probe,
        } => {
            let tail_len = returned.len();
            while let Some(event) = detached_rx.recv().await {
                returned.push_back(event);
            }
            finish_v1_handoff(inner, returned, tail_len);
            #[cfg(test)]
            if let Some(probe) = probe {
                let (probe, observation) =
                    probe.observe(rx, returned.iter().take(returned.len() - tail_len));
                probe.reach(observation).await;
            }
            let _ = done.send(());
            false
        }
    }
}

/// Complete one exact envelope at a time. Both the source and its full
/// admitted ticket set remain in the persistent front across every await.
/// Only Written plus journal confirmation permits pop/drop/finish_token.
async fn admit_held_batch(
    cell: &SessionCell,
    inner: &Arc<SessionInner>,
    rx: &mut SessionEventReceiver,
    tickets: &mut Vec<WriteTicket>,
    held: &mut VecDeque<DequeuedEvent>,
) {
    let mut made_room = false;
    while let Some(item) = held.front_mut() {
        let token = item.token;
        if !item.admitted {
            item.admitted = protocol::with_content_workspace(
                item.workspace.clone(),
                admit_held_root(cell, inner, item),
            )
            .await;
        }
        if !item.admitted {
            for ticket in &item.writes {
                if !tickets.contains(ticket) {
                    tickets.push(*ticket);
                }
            }
            if made_room || tickets.is_empty() {
                return;
            }
            if let Err(error) = inner.links.outbox.barrier(tickets).await {
                consumer_fault(inner, error);
                return;
            }
            made_room = true;
            continue;
        }
        made_room = false;
        if let Err(error) = inner.links.outbox.barrier(&item.writes).await {
            consumer_fault(inner, error);
            return;
        }
        if !flush_pending_journal(inner) {
            return;
        }
        let projection = inner.subagents.lock().expect("subagent projection").clone();
        if let Some(projection) = projection {
            projection.confirm_receipt(token).await;
        }
        // No suspension between acknowledging the actual write and retiring its token.
        let emitted = !item.root_rejected && !item.writes.is_empty();
        confirm_packet_terminal_writes(item, emitted);
        drop(held.pop_front());
        finish_token(rx, token);
    }
}

/// Enqueue one dequeued envelope. The caller's write token stays charged until
/// the saved ticket set's barrier succeeds.
async fn admit_held_root(
    cell: &SessionCell,
    inner: &Arc<SessionInner>,
    packet: &mut DequeuedEvent,
) -> bool {
    if packet.admitted {
        return true;
    }
    if let SessionEvent::ForkBarrier { done } = &packet.event {
        if let Some(done) = done.lock().expect("fork barrier").take() {
            let _ = done.send(());
        }
        return true;
    }
    if let SessionEvent::OutputBarrier { receipt } = &packet.event {
        // This fallback owns unconfirmed earlier work; it cannot claim that
        // the producer's exact output prefix has already been written.
        receipt.abandon();
        return true;
    }
    match cell
        .project_child(&packet.event, packet.token, packet.presentation.as_deref())
        .await
    {
        Ok(Some((writes, _emitted))) => {
            packet.writes = writes;
            if !flush_pending_journal(inner) {
                consumer_fault(
                    inner,
                    ProtocolError::internal("child journal append not confirmed"),
                );
                return false;
            }
            return true;
        }
        Err(error) => {
            consumer_fault(inner, error);
            packet.writes.extend(cell.take_child_writes());
            return false;
        }
        Ok(None) => {}
    }
    match admit_root_envelope(inner, packet).await {
        Ok(()) => true,
        Err(error) => {
            consumer_fault(inner, error);
            false
        }
    }
}

struct RootUpdate {
    params: serde_json::Value,
    journal: Option<PublicJournalAdmission>,
}

/// A stateful translator runs once for this exact dequeued packet. Every
/// admitted prefix and the original prepared suffix travel with that packet.
async fn admit_root_envelope(
    inner: &Arc<SessionInner>,
    packet: &mut DequeuedEvent,
) -> AcpResult<()> {
    if packet.admitted {
        return Ok(());
    }
    let binding = RootBinding {
        token: packet.token,
        source: packet.source.clone(),
    };
    if !packet.root_checked {
        // The existing, paid translator state already records terminal ids.
        // Query it only for a new packet: the same original packet must resume
        // its prepared suffix even after its stateful translation finished.
        let finished_compaction = match &packet.event {
            SessionEvent::CompactionStarted { id, .. }
            | SessionEvent::CompactionSummary { id, .. }
            | SessionEvent::CompactionFinished { id, .. } => {
                if inner.protocol_v2.load(Ordering::SeqCst) {
                    inner
                        .usage_v2
                        .lock()
                        .expect("v2 usage")
                        .compaction_is_terminal(id)
                } else {
                    inner
                        .usage
                        .lock()
                        .expect("usage")
                        .compaction_is_terminal(id)
                }
            }
            _ => false,
        };
        let mut cursor = inner.root_cursor.lock().expect("root source cursor");
        cursor.prune_background();
        let lawful = match &packet.source {
            Some(source) => {
                cursor.can_accept(&inner.owner.execution.session_id, source, &packet.event)
            }
            // Zero-payload controls may legitimately have no source snapshot.
            // Tokenless private adapters retain their existing test contract.
            None => {
                packet.token.is_none()
                    || root_global_event(&packet.event)
                    || matches!(
                        packet.event,
                        SessionEvent::StreamStarted
                            | SessionEvent::ReasoningStarted
                            | SessionEvent::ReasoningFinished { .. }
                            | SessionEvent::ToolCallWriting { .. }
                            | SessionEvent::Retrying { .. }
                            | SessionEvent::RetryAttemptStarted { .. }
                    )
            }
        };
        if !lawful || finished_compaction {
            packet.root_rejected = true;
            packet.admitted = true;
            return Ok(());
        }
        if cursor
            .boundary
            .as_ref()
            .is_some_and(|pending| !pending.matches(&binding))
        {
            return Err(ProtocolError::internal(
                "root source boundary still pending",
            ));
        }
        if let (
            SessionEvent::ToolFinished {
                call_id,
                display: Some(tools::ToolDisplayData::Execute(display)),
                ..
            },
            Some(source),
        ) = (&packet.event, &packet.source)
        {
            if display.task_id.is_some() {
                let bytes = background_source_storage_bytes(call_id.len());
                let funding = inner
                    .links
                    .content_budget
                    .try_reserve(1, bytes)
                    .map_err(|_| ProtocolError::internal("background source budget exhausted"))?;
                let start = cursor
                    .started
                    .as_ref()
                    .filter(|start| same_root_operation(start, source))
                    .unwrap_or(source);
                packet.background_registration = Some(Box::new(BackgroundOutputSource {
                    call_id: call_id.clone(),
                    start: Arc::downgrade(start),
                    finish: Arc::downgrade(source),
                    before_assistant: inner.history_before_assistant.load(Ordering::SeqCst),
                    next: None,
                    _funding: funding,
                }));
            }
        }
        if packet.token.is_some()
            && packet.source.as_ref().is_some_and(|source| {
                source
                    .display_source()
                    .owner
                    .turn_id
                    .as_deref()
                    .is_some_and(|turn| !turn.is_empty())
            })
            && !matches!(
                packet.event,
                SessionEvent::PromptCompletedBeforeStart { .. }
            )
        {
            // A future start cannot overtake a packet waiting even before its
            // stateful translator ran. This is the same original token/source.
            cursor.boundary = Some(binding.clone());
        }
        packet.root_checked = true;
    }
    if !packet.root_history_prepared {
        retain_root_history(inner, &packet.event)?;
        if root_turn_start(&packet.event).is_some() {
            if let Some(source) = &packet.source {
                inner
                    .history_epoch
                    .fetch_max(source.display_source().history_epoch, Ordering::SeqCst);
            }
        }
        if !packet.route_usage_is_sample() {
            packet.root_before_assistant = packet
                .source
                .as_ref()
                .and_then(|source| {
                    inner
                        .root_cursor
                        .lock()
                        .expect("root source cursor")
                        .background_before(source, &packet.event)
                })
                .unwrap_or_else(|| inner.history_before_assistant.load(Ordering::SeqCst));
        }
        packet.root_history_prepared = true;
    }
    if !packet.root_prepared {
        prepare_root_event_stage(
            inner,
            &packet.event,
            &binding,
            &mut packet.root_neutral_prepared,
        )?;
        packet.root_prepared = true;
    }
    let is_v2 = inner.protocol_v2.load(Ordering::SeqCst);
    if (is_v2 && matches!(&packet.event, SessionEvent::TurnPreparing { .. }))
        || matches!(
            &packet.event,
            SessionEvent::Stopped { .. }
                | SessionEvent::HistoryPosition { .. }
                | SessionEvent::StreamStarted
                | SessionEvent::ReasoningStarted
                | SessionEvent::ReasoningFinished { .. }
                | SessionEvent::RetryAttemptStarted { .. }
                | SessionEvent::ToolCallWriting { .. }
                | SessionEvent::PromptQueued { .. }
                | SessionEvent::PromptQueueState { .. }
                | SessionEvent::PromptSteered { .. }
                | SessionEvent::PromptCompletedBeforeStart {
                    report_idle: false,
                    ..
                }
                | SessionEvent::OperationStarted { .. }
                | SessionEvent::OperationFinished { .. }
                | SessionEvent::CompactionCompleted { .. }
                | SessionEvent::ExtensionOperationUpdated { .. }
                | SessionEvent::McpServersUpdated { .. }
        )
    {
        // These translator arms only update scalar state or return no updates.
        // They cannot drain a different packet's pending fallback or compete
        // with output for fresh global content credit.
        if is_v2 {
            let updates = inner
                .usage_v2
                .lock()
                .expect("v2 usage")
                .translate(&packet.event)?;
            debug_assert!(updates.is_empty());
        } else {
            let updates = inner
                .usage
                .lock()
                .expect("usage")
                .translate(&inner.handle.cwd(), &packet.event)?;
            debug_assert!(updates.is_empty());
        }
        inner
            .root_cursor
            .lock()
            .expect("root source cursor")
            .commit(&binding, &packet.event);
        packet.admitted = true;
        return Ok(());
    }
    if let SessionEvent::ConfigCommitted { config } = &packet.event {
        match emit_config_once(
            inner,
            config,
            if inner.protocol_v2.load(Ordering::SeqCst) {
                crate::ProtocolFlavor::V2
            } else {
                crate::ProtocolFlavor::V1
            },
        ) {
            Ok(writes) => packet.writes.extend(writes),
            Err(error) => {
                packet.writes.extend(std::mem::take(
                    &mut *inner
                        .failed_config_tickets
                        .lock()
                        .expect("failed config tickets"),
                ));
                return Err(error);
            }
        }
    } else {
        if let Some(error) = &packet.root_translation_error {
            return Err(error.clone());
        }
        if packet.root_updates.is_none() {
            let v2 = inner.protocol_v2.load(Ordering::SeqCst);
            let optimized_terminal = v2
                && packet.source.is_some()
                && match &packet.event {
                    SessionEvent::ToolOutputDelta { name, text, .. } => {
                        !text.is_empty() && crate::events::is_terminal_tool(name)
                    }
                    SessionEvent::ToolOutputBytes { name, bytes, .. } => {
                        !bytes.is_empty() && crate::events::is_terminal_tool(name)
                    }
                    _ => false,
                };
            let retained = if v2 {
                let usage = inner.usage_v2.lock().expect("v2 usage");
                if optimized_terminal {
                    usage.retained_root_output_bound(&packet.event)
                } else {
                    usage.retained_output_bound(&packet.event)
                }
            } else {
                let usage = inner.usage.lock().expect("usage");
                let compaction = if matches!(&packet.event, SessionEvent::CompactionFinished { .. })
                {
                    usage.retained_bytes()
                } else {
                    0
                };
                compaction.saturating_add(usage.retained_output_bound(&packet.event))
            };
            let display_bytes = if !v2 {
                let displays = inner.history_displays.lock().expect("history displays");
                match &packet.event {
                    SessionEvent::TextDelta { .. } => displays.0.as_ref(),
                    SessionEvent::ReasoningDelta { .. } => displays.1.as_ref(),
                    _ => None,
                }
                .map_or(0, |id| id.len())
            } else {
                0
            };
            let mut bound = crate::subagents::event_allocation_bound(
                &packet.event,
                inner.links.content_budget.snapshot().max_bytes,
            )
            .saturating_mul(8)
            .saturating_add(retained.saturating_mul(4))
            .saturating_add(8192)
            .saturating_add(display_bytes.saturating_mul(8));
            if optimized_terminal {
                // Root cursor validation binds the frozen source to this
                // session. Count the ID and derived terminal IDs for the
                // simultaneous SDK objects and retained JSON values.
                let limit = inner.links.content_budget.snapshot().max_bytes;
                let session_id = &inner.owner.execution.session_id;
                bound = bound.saturating_add(
                    chat::projection_value_bound(session_id, limit).saturating_mul(6),
                );
                if let SessionEvent::ToolOutputDelta { call_id, .. }
                | SessionEvent::ToolOutputBytes { call_id, .. } = &packet.event
                {
                    bound = bound.saturating_add(
                        chat::projection_value_bound(call_id, limit)
                            .saturating_add("agent-owned:".len())
                            .saturating_mul(4),
                    );
                }
            }
            // SDK DTOs, serialization and the retained JSON coexist at peak.
            let owner = root_buffer_owner(inner, bound)?;
            let translated = if v2 {
                let mut translator = inner.usage_v2.lock().expect("v2 usage");
                translator.prepare_translation(&packet.event)?;
                let updates = if let Some(origin) = packet.usage_origin() {
                    translator.prepare_route_usage(&packet.event, origin)
                } else {
                    translator.translate_prepared(&packet.event)
                };
                updates.and_then(|updates| {
                    updates
                        .into_iter()
                        .map(|mut update| {
                            inner.project_query_error(&packet.event, &mut update);
                            serde_json::to_value(v2::UpdateSessionNotification::new(
                                inner.handle.session_id(),
                                update,
                            ))
                            .map_err(|error| ProtocolError::internal(error.to_string()))
                        })
                        .collect::<AcpResult<Vec<_>>>()
                        .map(|rows| (rows, Vec::new()))
                })
            } else {
                let mut translator = inner.usage.lock().expect("usage");
                translator.prepare_translation(&packet.event)?;
                let (updates, refs) = if let Some(origin) = packet.usage_origin() {
                    (
                        translator.prepare_route_usage(&packet.event, origin)?,
                        Vec::new(),
                    )
                } else {
                    translator.translate_prepared_with_refs(&inner.handle.cwd(), &packet.event)?
                };
                match updates
                    .into_iter()
                    .map(|update| {
                        serde_json::to_value(v1::SessionNotification::new(
                            v1::SessionId::new(inner.handle.session_id()),
                            update,
                        ))
                        .map_err(|error| ProtocolError::internal(error.to_string()))
                    })
                    .collect::<AcpResult<Vec<_>>>()
                {
                    Ok(rows) => Ok((rows, refs)),
                    Err(error) => {
                        for r in refs {
                            r.confirm(tools::TerminalPresentationStatus::Discarded);
                        }
                        Err(error)
                    }
                }
            };
            let (updates, terminal_refs) = match translated {
                Ok(translated) => translated,
                Err(error) => {
                    packet.root_translation_error = Some(error.clone());
                    return Err(error);
                }
            };
            let mut rows = VecDeque::new();
            for mut params in updates {
                if !v2 {
                    let displays = inner.history_displays.lock().expect("history displays");
                    let id = match params["update"]["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => displays.0.as_ref(),
                        Some("agent_thought_chunk") => displays.1.as_ref(),
                        _ => None,
                    };
                    if let Some(id) = id {
                        if params["update"]["messageId"]
                            .as_str()
                            .is_none_or(|id| matches!(id, "agent" | "thought"))
                        {
                            params["update"]["messageId"] = serde_json::json!(id.value);
                        }
                    }
                }
                if !forward_update(inner, &params["update"]) {
                    continue;
                }
                packet.root_idle |= v2
                    && params["update"]["sessionUpdate"] == "state_update"
                    && params["update"]["state"] == "idle";
                // A v1 host report is transient like a v2 notice. It must not
                // claim the active assistant's journal ID or consume its skip.
                let host_report = !v2
                    && crate::events::background_report(&packet.event).is_some()
                    && params["update"]["sessionUpdate"] == "agent_message_chunk";
                rows.push_back(RootUpdate {
                    params,
                    journal: host_report.then_some(PublicJournalAdmission {
                        row: None,
                        skip_agent: false,
                    }),
                });
            }
            let bytes = std::mem::size_of::<RootPrepared>()
                .saturating_add(
                    rows.capacity()
                        .saturating_mul(std::mem::size_of::<RootUpdate>()),
                )
                .saturating_add(
                    rows.iter()
                        .map(|row| json_storage(&row.params))
                        .sum::<usize>(),
                )
                .saturating_add(
                    terminal_refs
                        .capacity()
                        .saturating_mul(std::mem::size_of::<tools::TerminalReferenceAck>()),
                );
            let prepared = root_buffer(
                Box::new(RootPrepared {
                    rows,
                    terminal_refs,
                }),
                owner,
                bytes,
            );
            if packet.usage_origin().is_some() || matches!(packet.event, SessionEvent::Usage { .. })
            {
                packet.mark_usage_prepared(v2);
            }
            packet.root_updates = Some(prepared);
        }
        let before_assistant =
            (!packet.route_usage_is_sample()).then_some(packet.root_before_assistant);
        let updates = packet.root_updates.as_mut().expect("prepared root updates");
        while let Some(update) = updates.value.rows.front_mut() {
            if update.journal.is_none() {
                let epoch = packet.source.as_ref().map_or_else(
                    || inner.history_epoch.load(Ordering::SeqCst),
                    |source| source.display_source().history_epoch,
                );
                let v2 = inner.protocol_v2.load(Ordering::SeqCst);
                if v2 && update.params["update"]["sessionUpdate"] == "plan_update" {
                    update.params["update"]["plan"]["planId"] =
                        serde_json::json!(crate::projection::plan_identity(
                            &inner.handle.session_path(),
                            epoch,
                            &inner.links.content_budget
                        )?);
                }
                let plan = if !v2 && update.params["update"]["sessionUpdate"] == "plan" {
                    Some(crate::projection::plan_identity(
                        &inner.handle.session_path(),
                        epoch,
                        &inner.links.content_budget,
                    )?)
                } else {
                    None
                };
                let displays = inner.history_displays.lock().expect("history displays");
                let display = if v2 {
                    update.params["update"]["messageId"].as_str()
                } else {
                    plan.as_deref().or_else(|| {
                        match update.params["update"]["sessionUpdate"].as_str() {
                            Some("agent_message_chunk") => {
                                displays.0.as_ref().map(|id| id.value.as_str())
                            }
                            Some("agent_thought_chunk") => {
                                displays.1.as_ref().map(|id| id.value.as_str())
                            }
                            _ => None,
                        }
                    })
                };
                update.journal = Some(prepare_public_journal_source(
                    inner,
                    if v2 {
                        crate::ProtocolFlavor::V2
                    } else {
                        crate::ProtocolFlavor::V1
                    },
                    display,
                    &update.params["update"],
                    packet.source.as_deref(),
                    before_assistant,
                )?);
            }
            // Standard v1 prompts are already displayed by the client. A
            // queued follow-up, however, owns an explicit echo waiter and must
            // publish that echo before its model turn is released.
            let queue_echo = if let SessionEvent::PromptStarted { prompt_id, .. } = &packet.event {
                inner
                    .pump
                    .lock()
                    .expect("event pump")
                    .as_ref()
                    .is_some_and(|pump| {
                        matches!(
                            pump.waiters.lock().expect("pump waiters").get(prompt_id),
                            Some(TurnWaiter::QueueEcho(_))
                        )
                    })
            } else {
                false
            };
            let root_v1_echo = !inner.protocol_v2.load(Ordering::SeqCst)
                && matches!(&packet.event, SessionEvent::PromptStarted { .. })
                && !queue_echo
                && update.params["update"]["sessionUpdate"] == "user_message_chunk";
            if !root_v1_echo {
                // The outgoing value is independent of the immutable retry body.
                let _copy = root_buffer_owner(inner, json_storage(&update.params))?;
                let send = || (inner.links.notify)("session/update", update.params.clone());
                let projection =
                    if matches!(packet.event, SessionEvent::AgentMessageReceived { .. })
                        && update.params["update"]["sessionUpdate"] == "agent_message_chunk"
                    {
                        inner.subagents.lock().expect("subagent projection").clone()
                    } else {
                        None
                    };
                if let Some(projection) = projection {
                    packet
                        .writes
                        .extend(projection.send_report_once(&packet.event, None, send)?);
                } else {
                    packet.writes.push(send()?);
                }
            }
            update
                .journal
                .take()
                .expect("prepared root journal")
                .commit(inner);
            updates.value.rows.pop_front();
            let bytes = std::mem::size_of::<RootPrepared>()
                .saturating_add(
                    updates
                        .value
                        .rows
                        .capacity()
                        .saturating_mul(std::mem::size_of::<RootUpdate>()),
                )
                .saturating_add(
                    updates
                        .value
                        .rows
                        .iter()
                        .map(|row| json_storage(&row.params))
                        .sum::<usize>(),
                )
                .saturating_add(
                    updates
                        .value
                        .terminal_refs
                        .capacity()
                        .saturating_mul(std::mem::size_of::<tools::TerminalReferenceAck>()),
                );
            updates._owner.retained.replace(bytes);
        }
    }
    commit_root_fallbacks(inner, &binding, &mut packet.writes).await?;
    if !flush_pending_journal(inner) {
        return Err(ProtocolError::internal(
            "history projection persistence failed",
        ));
    }
    if let SessionEvent::CompactionFinished { id, .. } = &packet.event {
        inner
            .pending_neutral
            .lock()
            .expect("neutral compaction")
            .remove(id);
    }
    // Keep the tentative state on the original packet through retries. It is
    // committed only after its output and pending journal have been admitted.
    if let Some(v2) = packet.prepared_usage_is_v2() {
        let origin = packet.usage_origin();
        if v2 {
            inner
                .usage_v2
                .lock()
                .expect("v2 usage")
                .commit_usage(&packet.event, origin);
        } else {
            inner
                .usage
                .lock()
                .expect("usage")
                .commit_usage(&packet.event, origin);
        }
    }
    {
        let mut cursor = inner.root_cursor.lock().expect("root source cursor");
        if let Some(mut background) = packet.background_registration.take() {
            background.next = cursor.background.take();
            cursor.background = Some(background);
        }
        cursor.commit(&binding, &packet.event);
    }
    inner.query_admitted(&packet.event, &packet.writes);
    packet.admitted = true;
    Ok(())
}

fn finish_token(rx: &mut SessionEventReceiver, token: Option<EventWriteToken>) {
    if let Some(token) = token {
        rx.finish_write_token(token);
    }
}

fn finish_reads(rx: &mut SessionEventReceiver, reads: &mut Vec<EventWriteToken>) {
    for token in reads.drain(..) {
        rx.finish_write_token(token);
    }
}

// Drain early under memory pressure as well as after a fixed number of
// tickets: a small connection budget can fill before the ticket window does.
fn written_window_due(inner: &SessionInner, tickets: usize) -> bool {
    let usage = inner.links.content_budget.snapshot();
    tickets >= 48
        || usage.bytes >= usage.max_bytes.saturating_sub(usage.max_bytes / 4)
        || usage.items >= usage.max_items.saturating_sub(usage.max_items / 4)
}

async fn release_written(
    inner: &SessionInner,
    rx: &mut SessionEventReceiver,
    tickets: &mut Vec<WriteTicket>,
    reads: &mut Vec<EventWriteToken>,
) -> AcpResult<()> {
    inner.links.outbox.barrier(tickets).await?;
    tickets.clear();
    finish_reads(rx, reads);
    Ok(())
}

// Observe the already-admitted prefix while also receiving new events. A
// completed physical flush may release its source credit even when the next
// producer is waiting for that very credit. This wait does not impose a
// separate deadline: the transport owns its progress and termination policy.
async fn observe_written_window(inner: &SessionInner, tickets: &[WriteTicket]) -> AcpResult<()> {
    let control = inner.links.outbox.control();
    for ticket in tickets {
        if let crate::sdk_transport::WriteReceipt::TransportEnded(_) =
            control.wait_receipt(*ticket).await
        {
            return Err(ProtocolError::internal(
                "transport ended before the ticket was flushed",
            ));
        }
    }
    Ok(())
}

fn emit_v2(
    inner: &SessionInner,
    session_id: &str,
    update: v2::SessionUpdate,
) -> AcpResult<Option<WriteTicket>> {
    let note = v2::UpdateSessionNotification::new(session_id, update);
    let mut params =
        serde_json::to_value(&note).map_err(|error| ProtocolError::internal(error.to_string()))?;
    if !forward_update(inner, &params["update"]) {
        return Ok(None);
    }
    if params["update"]["sessionUpdate"] == "plan_update" {
        params["update"]["plan"]["planId"] = serde_json::json!(crate::projection::plan_identity(
            &inner.handle.session_path(),
            inner.history_epoch.load(Ordering::SeqCst),
            &inner.links.content_budget,
        )?);
    }
    let display_id = params["update"]["messageId"].as_str().map(str::to_string);
    let row = prepare_public_journal(
        inner,
        crate::ProtocolFlavor::V2,
        display_id.as_deref(),
        &params["update"],
    )?;
    let ticket = (inner.links.notify)("session/update", params)?;
    row.commit(inner);
    Ok(Some(ticket))
}

fn compaction_terminal_undelivered(error: &ProtocolError) -> bool {
    error
        .message
        .contains(shell::COMPACTION_TERMINAL_UNDELIVERED)
}

fn classify_stop(
    outcome: &TurnOutcome,
    cause: Option<&StopCause>,
    client_cancelled: bool,
) -> Result<v1::StopReason, ProtocolError> {
    let finished_normally = matches!(
        outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty | TurnOutcome::PermissionDenied
    );
    let cancelled = matches!(outcome, TurnOutcome::Cancelled)
        || matches!(cause, Some(StopCause::Cancel))
        || (client_cancelled && !finished_normally);
    if cancelled && !finished_normally {
        return Ok(v1::StopReason::Cancelled);
    }
    if matches!(cause, Some(StopCause::ProviderRefusal)) {
        return Ok(v1::StopReason::Refusal);
    }
    if matches!(cause, Some(StopCause::TokenLimit)) {
        return Ok(v1::StopReason::MaxTokens);
    }
    if matches!(cause, Some(StopCause::RequestLimit))
        || matches!(outcome, TurnOutcome::MaxTurnsReached { .. })
    {
        return Ok(v1::StopReason::MaxTurnRequests);
    }
    if matches!(cause, Some(StopCause::Stationarity))
        || matches!(outcome, TurnOutcome::StationarityEnded)
    {
        return Err(ProtocolError::internal("stationarity"));
    }
    if let TurnOutcome::Error { message } = outcome {
        return Err(ProtocolError::internal(message.clone()));
    }
    if let TurnOutcome::RejectedInteraction { code, message } = outcome {
        return Err(ProtocolError::new(*code, message.clone()));
    }
    if matches!(cause, Some(StopCause::Error)) {
        return Err(ProtocolError::internal("turn failed"));
    }
    Ok(v1::StopReason::EndTurn)
}

#[async_trait]
impl OwnedResource for SessionCell {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        self.close_for_resource()
            .await
            .map(|_| ())
            .map_err(|error| match error {
                CloseWaitError::Unconfirmed(error) => {
                    ResourceCleanupError::unconfirmed(error.message)
                }
                CloseWaitError::Other(error) => {
                    ResourceCleanupError::new(ResourceId::raw_zero(), error.message)
                }
            })
    }
}

async fn recv_event<'a>(events: &'a mut EventHold<'_>) -> Option<&'a mut DequeuedEvent> {
    let packet = events.rx.as_mut()?.recv().await?;
    events.workspace = packet.workspace.clone();
    events.source = packet.source.clone();
    if let Some(token) = packet.token {
        events.reads.push(token);
    }
    events.packets.push(packet);
    events.packets.last_mut()
}

async fn sleep_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

fn close_interaction_permit(inner: &SessionInner) {
    if let Some(permit) = inner
        .interaction_permit
        .lock()
        .expect("interaction permit")
        .take()
    {
        permit.close();
    }
}

/// Dedupe direct idle updates against the same actor event retained for the
/// next prompt. Emission and the claim share one short synchronous lock.
#[cfg(any(test, feature = "test-support"))]
fn consumer_event_kind(event: &SessionEvent) -> &'static str {
    match event {
        SessionEvent::SubagentTranscript { event, .. } => match event.as_ref() {
            SessionEvent::HistoryPosition { .. } => "child history position",
            SessionEvent::PromptStarted { .. } => "child prompt started",
            SessionEvent::TextDelta { .. } => "child text",
            SessionEvent::SubagentUpdated { .. } => "nested child update",
            SessionEvent::SubagentStatusChanged { .. } => "nested child status",
            _ => "other child transcript",
        },
        SessionEvent::SubagentUpdated { .. } => "child update",
        SessionEvent::SubagentStatusChanged { .. } => "child status",
        SessionEvent::ConfigCommitted { .. } => "configuration",
        SessionEvent::TextDelta { .. } => "root text",
        SessionEvent::PromptStarted { .. } => "root prompt started",
        SessionEvent::TurnEnded { .. } => "root turn ended",
        _ => "other root event",
    }
}

#[cfg(any(test, feature = "test-support"))]
fn consumer_fault_for_event(inner: &SessionInner, error: ProtocolError, event: &SessionEvent) {
    consumer_fault_inner(inner, error, Some(consumer_event_kind(event)));
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn consumer_fault_for_event(inner: &SessionInner, error: ProtocolError, _event: &SessionEvent) {
    consumer_fault_inner(inner, error, None);
}

#[cfg(any(test, feature = "test-support"))]
fn record_consumer_failure_event(inner: &SessionInner, event: Option<&'static str>) {
    *inner
        .consumer_failure_event
        .lock()
        .expect("consumer failure event") = event;
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn record_consumer_failure_event(_inner: &SessionInner, _event: Option<&'static str>) {}

fn consumer_fault(inner: &SessionInner, error: ProtocolError) {
    consumer_fault_inner(inner, error, None);
}

fn consumer_fault_inner(inner: &SessionInner, error: ProtocolError, event: Option<&'static str>) {
    let mut failure = inner.consumer_failure.lock().expect("consumer failure");
    if failure.is_none() {
        record_consumer_failure_event(inner, event);
        *failure = Some(error);
    }
    drop(failure);
    close_interaction_permit(inner);
    inner.closed.store(true, Ordering::SeqCst);
    inner.cancel.cancel();
    inner
        .turn_cancel
        .lock()
        .expect("turn cancel")
        .cancel_silent();
    inner.handle.send(SessionCommand::Shutdown);
}

/// Prepared journal decision: rejection drops the row and preserves the skip.
struct PublicJournalAdmission {
    row: Option<crate::projection::PreparedRow>,
    skip_agent: bool,
}
impl PublicJournalAdmission {
    fn commit(self, inner: &SessionInner) {
        if self.skip_agent {
            inner.skip_agent_journal.store(false, Ordering::SeqCst);
        }
        if let Some(row) = self.row {
            inner.pending_journal.commit(row);
        }
    }
}

fn prepare_public_journal(
    inner: &SessionInner,
    flavor: crate::ProtocolFlavor,
    display_id: Option<&str>,
    update: &serde_json::Value,
) -> AcpResult<PublicJournalAdmission> {
    prepare_public_journal_source(inner, flavor, display_id, update, None, None)
}
fn prepare_public_journal_source(
    inner: &SessionInner,
    flavor: crate::ProtocolFlavor,
    display_id: Option<&str>,
    update: &serde_json::Value,
    source: Option<&shell::PresentationSource>,
    before_assistant: Option<u64>,
) -> AcpResult<PublicJournalAdmission> {
    if matches!(
        update["sessionUpdate"].as_str(),
        Some("user_message" | "user_message_chunk" | "agent_message" | "agent_message_chunk")
    ) && inner.query_owns(source)
    {
        return Ok(PublicJournalAdmission {
            row: None,
            skip_agent: false,
        });
    }
    let skip_agent = matches!(
        update["sessionUpdate"].as_str(),
        Some("agent_message" | "agent_message_chunk")
    ) && inner.skip_agent_journal.load(Ordering::SeqCst);
    let row = if crate::observability::is_compaction_update(update) || skip_agent {
        None
    } else {
        let turn_id = inner.history_turn.lock().expect("history turn");
        inner.pending_journal.prepare_public(
            crate::projection::PublicRowContext {
                session: &inner.handle.session_path(),
                epoch: source.map_or_else(
                    || inner.history_epoch.load(Ordering::SeqCst),
                    |source| source.display_source().history_epoch,
                ),
                flavor,
                turn_id: source.map_or_else(
                    || turn_id.as_ref().map_or("", |id| id.value.as_str()),
                    |source| {
                        source
                            .display_source()
                            .owner
                            .turn_id
                            .as_deref()
                            .unwrap_or_default()
                    },
                ),
                display_id,
                source: source.map(shell::PresentationSource::display_source),
                before_assistant: Some(
                    before_assistant
                        .unwrap_or_else(|| inner.history_before_assistant.load(Ordering::SeqCst)),
                ),
            },
            update,
        )?
    };
    Ok(PublicJournalAdmission { row, skip_agent })
}

fn forward_update(inner: &SessionInner, update: &serde_json::Value) -> bool {
    let caps = client_observability(inner);
    if crate::observability::is_compaction_update(update) && !caps.compaction {
        return false;
    }
    if crate::observability::is_notice_update(update) && !caps.notices {
        return false;
    }
    true
}

fn client_observability(inner: &SessionInner) -> crate::observability::ClientObservability {
    let capabilities = inner
        .links
        .client_capabilities
        .lock()
        .expect("capabilities")
        .clone();
    crate::observability::ClientObservability::from_capabilities(
        inner.protocol_v2.load(Ordering::SeqCst),
        &capabilities,
    )
}

fn retained_identity(inner: &SessionInner, id: &str) -> AcpResult<Arc<PaidBuffer<String>>> {
    let bytes = id.len().saturating_add(
        std::mem::size_of::<PaidBuffer<String>>() + 2 * std::mem::size_of::<usize>(),
    );
    let owner = root_buffer_owner(inner, bytes)?;
    Ok(Arc::new(root_buffer(id.to_owned(), owner, bytes)))
}

fn retain_root_history(inner: &SessionInner, event: &SessionEvent) -> AcpResult<()> {
    match event {
        SessionEvent::DisplayStarted { id, kind, source } => {
            let mut displays = inner.history_displays.lock().expect("history displays");
            let slot = match kind {
                protocol::DisplayKind::Assistant => Some(&mut displays.0),
                protocol::DisplayKind::Thought => Some(&mut displays.1),
                _ => None,
            };
            if let Some(slot) = slot {
                if slot.as_ref().is_none_or(|old| old.value != *id) {
                    *slot = Some(retained_identity(inner, id)?);
                }
            }
            // The DTO can have been allocated before a native rewrite. Keep
            // its own identity without rewinding the live session epoch.
            inner
                .history_epoch
                .fetch_max(source.history_epoch, Ordering::SeqCst);
        }
        SessionEvent::PromptStarted { prompt_id, .. }
        | SessionEvent::BackgroundWakeStarted {
            turn_id: prompt_id, ..
        } => {
            let mut turn = inner.history_turn.lock().expect("history turn");
            if turn.as_ref().is_none_or(|old| old.value != *prompt_id) {
                *turn = Some(retained_identity(inner, prompt_id)?);
            }
            inner.history_before_assistant.store(0, Ordering::SeqCst);
        }
        SessionEvent::HistoryPosition {
            before_assistant_ordinal,
        } => {
            inner
                .history_before_assistant
                .store(*before_assistant_ordinal, Ordering::SeqCst);
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
fn prepare_root_event(inner: &SessionInner, event: &SessionEvent) -> AcpResult<()> {
    retain_root_history(inner, event)?;
    prepare_root_event_stage(inner, event, &RootBinding::default(), &mut false)?;
    if let SessionEvent::CompactionFinished { id, .. } = event {
        inner
            .pending_neutral
            .lock()
            .expect("neutral compaction")
            .remove(id);
    }
    Ok(())
}
fn bind_neutral(entry: &PendingNeutral, binding: &RootBinding) -> AcpResult<()> {
    if entry
        .preparing
        .as_ref()
        .is_some_and(|pending| !pending.matches(binding))
    {
        return Err(ProtocolError::internal("compaction prepare token mismatch"));
    }
    match (&entry.source, &binding.source) {
        (Some(old), Some(source))
            if same_root_operation(old, source)
                && source.display_source().history_epoch >= old.display_source().history_epoch => {}
        (None, None) => {}
        (None, Some(_))
            if entry.start.is_none() && entry.parts.is_empty() && entry.rows.is_none() => {}
        _ => {
            return Err(ProtocolError::internal(
                "compaction recovery source mismatch",
            ));
        }
    }
    Ok(())
}
fn prepare_root_event_stage(
    inner: &SessionInner,
    event: &SessionEvent,
    binding: &RootBinding,
    neutral_done: &mut bool,
) -> AcpResult<()> {
    if !matches!(
        event,
        SessionEvent::CompactionStarted { .. }
            | SessionEvent::CompactionSummary { .. }
            | SessionEvent::CompactionFinished { .. }
    ) {
        return queue_notice_fallback_bound(inner, event, binding);
    }
    if let SessionEvent::CompactionFinished { id, epoch, .. } = event {
        let mut pending = inner.pending_neutral.lock().expect("neutral compaction");
        let entry = pending_neutral_entry(inner, &mut pending, id)?;
        if entry.rows.is_some() && entry.terminal_token != binding.token {
            return Err(ProtocolError::internal(
                "compaction recovery token mismatch",
            ));
        }
        bind_neutral(entry, binding)?;
        entry.preparing = Some(binding.clone());
        if !*neutral_done {
            if entry.rows.is_none() {
                let terminal = prepare_neutral_body(inner, event)?;
                let mut rows = VecDeque::new();
                if let Some(start) = entry.start.take() {
                    rows.push_back(PendingNeutralRow {
                        body: start,
                        prepared: None,
                    });
                }
                rows.extend(entry.parts.drain(..).map(|body| PendingNeutralRow {
                    body,
                    prepared: None,
                }));
                rows.push_back(PendingNeutralRow {
                    body: terminal,
                    prepared: None,
                });
                entry.rows = Some(rows);
                entry.epoch = Some(*epoch);
                entry.terminal_token = binding.token;
                entry.source = binding.source.clone();
            }
            if entry.epoch != Some(*epoch) {
                return Err(ProtocolError::internal(
                    "compaction recovery epoch mismatch",
                ));
            }
            let session = inner.handle.session_path();
            let rows = entry.rows.as_mut().expect("sealed neutral group");
            while let Some(row) = rows.front_mut() {
                if row.prepared.is_none() {
                    row.prepared = Some(
                        inner
                            .pending_journal
                            .prepare_neutral(&session, *epoch, &row.body)?,
                    );
                }
                if crate::projection::consume_neutral_journal_fault(&session) {
                    return Err(ProtocolError::internal(
                        "injected history projection failure",
                    ));
                }
                inner
                    .pending_journal
                    .append_prepared(&session, row.prepared.as_ref().unwrap())?;
                rows.pop_front();
            }
            *neutral_done = true;
        }
        queue_compaction_fallback_bound(inner, event, binding)?;
        // Keep the sealed group and exact terminal token until the original
        // packet completes translation, native fallback and outbound admission.
        return Ok(());
    }
    if !*neutral_done {
        let body = prepare_neutral_body(inner, event)?;
        let id = body["id"].as_str().unwrap_or_default();
        let mut pending = inner.pending_neutral.lock().expect("neutral compaction");
        let entry = pending_neutral_entry(inner, &mut pending, id)?;
        bind_neutral(entry, binding)?;
        if entry.rows.is_some() {
            return Err(ProtocolError::internal("compaction group already sealed"));
        }
        if matches!(event, SessionEvent::CompactionStarted { .. })
            && entry.start.is_some()
            && entry.start_token != binding.token
        {
            return Err(ProtocolError::internal("compaction start token mismatch"));
        }
        entry.preparing = Some(binding.clone());
        entry.source = binding.source.clone();
        if matches!(event, SessionEvent::CompactionStarted { .. }) {
            entry.start = Some(body);
            entry.start_token = binding.token;
        } else {
            entry.parts.push(body);
        }
        *neutral_done = true;
    }
    queue_compaction_fallback_bound(inner, event, binding)?;
    let id = match event {
        SessionEvent::CompactionStarted { id, .. } | SessionEvent::CompactionSummary { id, .. } => {
            id
        }
        _ => unreachable!(),
    };
    if let Some(entry) = inner
        .pending_neutral
        .lock()
        .expect("neutral compaction")
        .get_mut(id)
    {
        entry.preparing = None;
    }
    Ok(())
}

fn pending_neutral_entry<'a>(
    inner: &SessionInner,
    pending: &'a mut HashMap<String, PendingNeutral>,
    id: &str,
) -> AcpResult<&'a mut PendingNeutral> {
    if !pending.contains_key(id) {
        let bytes = id.len().saturating_add(root_buffer_slot());
        let mut owner = root_buffer_owner(inner, bytes)?;
        owner.retained.replace(bytes);
        pending.insert(
            id.to_owned(),
            PendingNeutral {
                _key_owner: Some(owner),
                ..Default::default()
            },
        );
    }
    Ok(pending.get_mut(id).expect("prepared neutral key"))
}

fn prepare_neutral_body(
    inner: &SessionInner,
    event: &SessionEvent,
) -> AcpResult<PaidBuffer<serde_json::Value>> {
    let slot = root_buffer_slot();
    let owner = root_buffer_owner(
        inner,
        crate::subagents::event_allocation_bound(
            event,
            inner.links.content_budget.snapshot().max_bytes,
        )
        .saturating_add(slot),
    )?;
    let (epoch, body) = neutral_body(event).expect("compaction event");
    let bytes = json_storage(&body).saturating_add(slot);
    inner.history_epoch.fetch_max(epoch, Ordering::SeqCst);
    Ok(root_buffer(body, owner, bytes))
}

fn neutral_body(event: &SessionEvent) -> Option<(u64, serde_json::Value)> {
    match event {
        SessionEvent::CompactionStarted { id, epoch, .. } => {
            Some((*epoch, serde_json::json!({"op":"start","id":id})))
        }
        SessionEvent::CompactionSummary {
            id,
            text,
            op,
            epoch,
        } => {
            let op = match op {
                shell::CompactionSummaryOp::Append => "chunk",
                shell::CompactionSummaryOp::Replace => "replace",
                shell::CompactionSummaryOp::Clear => "clear",
            };
            Some((*epoch, serde_json::json!({"op":op,"id":id,"text":text})))
        }
        SessionEvent::CompactionFinished {
            id,
            status,
            error,
            epoch,
        } => {
            let status = match status {
                shell::CompactionTerminal::Completed => "completed",
                shell::CompactionTerminal::Failed => "failed",
                shell::CompactionTerminal::Cancelled => "cancelled",
            };
            Some((
                *epoch,
                serde_json::json!({"op":"finish","id":id,"status":status,"error":error}),
            ))
        }
        _ => None,
    }
}

fn queue_compaction_fallback_bound(
    inner: &SessionInner,
    event: &SessionEvent,
    binding: &RootBinding,
) -> AcpResult<()> {
    if client_observability(inner).compaction {
        return Ok(());
    }
    match event {
        SessionEvent::CompactionSummary {
            id,
            text,
            op: shell::CompactionSummaryOp::Replace,
            ..
        } => {
            let bytes = text
                .len()
                .saturating_add(id.len())
                .saturating_add(root_buffer_slot());
            let owner = root_buffer_owner(inner, bytes)?;
            *inner.fallback_summary.lock().expect("fallback summary") = Some(PendingSummary {
                id: id.clone(),
                source: binding.source.clone(),
                text: root_buffer(text.clone(), owner, bytes),
            });
        }
        SessionEvent::CompactionFinished {
            id, status, error, ..
        } => {
            let mut summary = inner.fallback_summary.lock().expect("fallback summary");
            if summary.as_ref().is_some_and(|summary| {
                summary.id != *id
                    || match (&summary.source, &binding.source) {
                        (Some(old), Some(source)) => {
                            !same_root_operation(old, source)
                                || old.display_source().history_epoch
                                    > source.display_source().history_epoch
                        }
                        (None, None) => false,
                        _ => true,
                    }
            }) {
                return Err(ProtocolError::internal(
                    "compaction fallback source mismatch",
                ));
            }
            let word = match status {
                shell::CompactionTerminal::Completed => "completed",
                shell::CompactionTerminal::Failed => "failed",
                shell::CompactionTerminal::Cancelled => "cancelled",
            };
            let length = "Compaction "
                .len()
                .saturating_add(word.len())
                .saturating_add(1)
                .saturating_add(error.as_ref().map_or(0, |s| s.len().saturating_add(1)))
                .saturating_add(
                    summary
                        .as_ref()
                        .map_or(0, |s| s.text.len().saturating_add(2)),
                );
            let bytes = length.saturating_add(root_buffer_slot());
            let owner = root_buffer_owner(inner, bytes)?;
            let mut text = String::with_capacity(length);
            text.push_str("Compaction ");
            text.push_str(word);
            text.push('.');
            if let Some(error) = error.as_ref().filter(|error| !error.is_empty()) {
                text.push(' ');
                text.push_str(error);
            }
            if let Some(summary) = summary.as_ref().filter(|summary| !summary.text.is_empty()) {
                text.push_str("\n\n");
                text.push_str(&summary.text);
            }
            let kind = if matches!(status, shell::CompactionTerminal::Completed)
                && error.as_deref().is_none_or(str::is_empty)
                && summary.as_ref().is_some_and(|s| !s.text.is_empty())
            {
                protocol::NativeFallbackKind::CompactionSummary
            } else {
                protocol::NativeFallbackKind::Notice
            };
            queue_fallback_bound(inner, root_buffer(text, owner, bytes), binding, kind)?;
            summary.take();
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
fn queue_notice_fallback(inner: &SessionInner, event: &SessionEvent) -> AcpResult<()> {
    queue_notice_fallback_bound(inner, event, &RootBinding::default())
}
fn queue_notice_fallback_bound(
    inner: &SessionInner,
    event: &SessionEvent,
    binding: &RootBinding,
) -> AcpResult<()> {
    if client_observability(inner).notices {
        return Ok(());
    }
    let (prefix, text) = match event {
        SessionEvent::ImagesOmitted => ("", "Images omitted for this model."),
        SessionEvent::Notice { text } => ("", text.as_str()),
        SessionEvent::Error { message } => ("Error: ", message.as_str()),
        _ => return Ok(()),
    };
    let length = prefix.len().saturating_add(text.len());
    let bytes = length.saturating_add(root_buffer_slot());
    let owner = root_buffer_owner(inner, bytes)?;
    let mut fallback = String::with_capacity(length);
    fallback.push_str(prefix);
    fallback.push_str(text);
    queue_fallback_bound(
        inner,
        root_buffer(fallback, owner, bytes),
        binding,
        protocol::NativeFallbackKind::Notice,
    )?;
    Ok(())
}

fn queue_fallback_bound(
    inner: &SessionInner,
    text: PaidBuffer<String>,
    binding: &RootBinding,
    kind: protocol::NativeFallbackKind,
) -> AcpResult<()> {
    // Prepare and fund the native copy/encoded row/scanner before this entry
    // accepts the fallback responsibility. Ownership moves into the same actor.
    let turn = inner.history_turn.lock().expect("history turn");
    let source_bytes = binding.source.as_ref().map_or_else(
        || {
            inner
                .handle
                .session_id()
                .len()
                .saturating_mul(2)
                .saturating_add(turn.as_ref().map_or(0, |t| t.len()))
        },
        |s| {
            let s = s.display_source();
            s.owner
                .session_id
                .len()
                .saturating_add(s.owner.executor_id.as_ref().map_or(0, String::len))
                .saturating_add(s.owner.turn_id.as_ref().map_or(0, String::len))
        },
    );
    let _metadata = root_buffer_owner(
        inner,
        source_bytes
            .saturating_add(chat::NATIVE_FALLBACK_DISPLAY_ID_BYTES)
            .saturating_add(std::mem::size_of::<protocol::NativeAssistantDisplay>()),
    )?;
    let id = chat::native_fallback_display_id();
    let source = binding.source.as_ref().map_or_else(
        || protocol::DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: inner.handle.session_id(),
                executor_id: Some(inner.handle.session_id()),
                turn_id: turn.as_ref().map(|t| t.value.clone()),
            },
            history_epoch: inner.history_epoch.load(Ordering::SeqCst),
        },
        |s| s.display_source().clone(),
    );
    drop(turn);
    let display = protocol::NativeAssistantDisplay {
        fallback: Some(kind),
        stream: None,
        id: id.clone(),
        source,
    };
    let request = inner
        .handle
        .prepare_native_assistant_display(&text, &display, &inner.links.content_budget)
        .map_err(|_| ProtocolError::internal("native fallback preparation failed"))?;
    inner
        .pending_fallback
        .lock()
        .expect("fallback")
        .push_back(PendingFallback {
            binding: binding.clone(),
            text,
            id,
            history: FallbackHistory::Pending(request),
        });
    Ok(())
}

#[cfg(test)]
async fn commit_pending_fallbacks(
    inner: &Arc<SessionInner>,
    tickets: &mut Vec<WriteTicket>,
) -> AcpResult<()> {
    commit_root_fallbacks(inner, &RootBinding::default(), tickets).await
}
async fn commit_root_fallbacks(
    inner: &Arc<SessionInner>,
    binding: &RootBinding,
    tickets: &mut Vec<WriteTicket>,
) -> AcpResult<()> {
    loop {
        let available = std::future::poll_fn(|cx| {
            let mut pending = inner.pending_fallback.lock().expect("fallback");
            let Some(entry) = pending
                .iter_mut()
                .find(|entry| entry.binding.matches(binding))
            else {
                return std::task::Poll::Ready(Ok(false));
            };
            if let FallbackHistory::Pending(request) = &mut entry.history {
                if request.phase() == chat::NativeAppendPhase::Prepared
                    && crate::projection::consume_fallback_commit_fault(
                        &inner.handle.session_path(),
                    )
                {
                    return std::task::Poll::Ready(Err(ProtocolError::internal(
                        "compaction fallback commit failed",
                    )));
                }
                match request.poll_resume(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Err(_)) => {
                        return std::task::Poll::Ready(Err(ProtocolError::internal(
                            "compaction fallback commit failed",
                        )));
                    }
                    std::task::Poll::Ready(Ok(receipt)) => {
                        // This actual actor-selected occurrence also advances
                        // later public predecessor markers in its original turn.
                        let current = inner.root_cursor.lock().expect("root source cursor");
                        let same_source = entry.binding.source.as_ref().map_or_else(
                            || inner.history_turn.lock().expect("history turn").is_none(),
                            |source| {
                                current
                                    .current
                                    .as_ref()
                                    .is_some_and(|live| same_root_operation(source, live))
                                    && source.display_source().history_epoch
                                        == receipt.history_epoch
                            },
                        );
                        if same_source
                            && inner.history_epoch.load(Ordering::SeqCst) == receipt.history_epoch
                        {
                            inner
                                .history_before_assistant
                                .fetch_max(receipt.assistant_ordinal as u64 + 1, Ordering::SeqCst);
                        }
                        entry.history = FallbackHistory::Complete(receipt);
                    }
                }
            }
            let FallbackHistory::Complete(_receipt) = &entry.history else {
                unreachable!()
            };
            std::task::Poll::Ready(Ok(true))
        })
        .await?;
        if !available {
            return Ok(());
        }
        let mut pending = inner.pending_fallback.lock().expect("fallback");
        let Some(index) = pending
            .iter()
            .position(|entry| entry.binding.matches(binding))
        else {
            continue;
        };
        let entry = &pending[index];
        // SDK chunk and encoded notification are simultaneous independent copies.
        let bytes = entry
            .text
            .len()
            .saturating_mul(8)
            .saturating_add(root_buffer_slot());
        let _wire_owner = root_buffer_owner(inner, bytes)?;
        inner.skip_agent_journal.store(true, Ordering::SeqCst);
        let ticket = if inner.protocol_v2.load(Ordering::SeqCst) {
            let chunk = v2::ContentChunk::new(
                v2::ContentBlock::Text(v2::TextContent::new(entry.text.value.clone())),
                entry.id.clone(),
            );
            emit_v2(
                inner,
                &inner.handle.session_id(),
                v2::SessionUpdate::AgentMessageChunk(chunk),
            )
        } else {
            let chunk = v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(
                entry.text.value.clone(),
            )))
            .message_id(v1::MessageId::new(entry.id.clone()));
            SessionCell {
                inner: Arc::clone(inner),
            }
            .emit(
                &v1::SessionId::new(inner.handle.session_id()),
                v1::SessionUpdate::AgentMessageChunk(chunk),
            )
        }?;
        if let Some(ticket) = ticket {
            tickets.push(ticket);
        }
        // No await separates successful admission from transferring its receipt.
        pending.remove(index);
    }
}

fn flush_pending_journal(inner: &SessionInner) -> bool {
    inner.pending_journal.flush(&inner.handle.session_path())
}

fn emit_config_once(
    inner: &SessionInner,
    config: &shell::CommittedConfig,
    flavor: crate::ProtocolFlavor,
) -> AcpResult<Vec<WriteTicket>> {
    let mut delivered = inner.config_delivered.lock().expect("config revisions");
    let start = {
        let cursor = inner.config_emit_at.lock().expect("config emit cursor");
        if cursor.0 == config.revision {
            usize::from(cursor.1)
        } else {
            0
        }
    };
    if start == 0 && config.revision <= delivered.0 {
        return Ok(delivered.1.clone());
    }
    let view = crate::ConfigView::from_runtime(config, crate::ConfigCapabilities::default());
    let session_id = inner.handle.session_id();
    if start == 0 && crate::config::take_config_notification_fault(&session_id) {
        return Err(ProtocolError::internal(
            "injected config notification rejection",
        ));
    }
    let mut tickets = Vec::new();
    match flavor {
        crate::ProtocolFlavor::V1 => {
            let updates = [
                v1::SessionUpdate::ConfigOptionUpdate(v1::ConfigOptionUpdate::new(view.v1_options)),
                v1::SessionUpdate::CurrentModeUpdate(v1::CurrentModeUpdate::new(
                    view.modes.current_mode_id,
                )),
            ];
            for (index, update) in updates.into_iter().enumerate().skip(start) {
                let note = v1::SessionNotification::new(session_id.clone(), update);
                let params = serde_json::to_value(note)
                    .map_err(|_| ProtocolError::internal("configuration encoding failed"))?;
                match (inner.links.notify)("session/update", params) {
                    Ok(ticket) => tickets.push(ticket),
                    Err(error) => {
                        *inner.config_emit_at.lock().expect("config emit cursor") =
                            (config.revision, index as u16);
                        inner
                            .failed_config_tickets
                            .lock()
                            .expect("failed config tickets")
                            .extend(tickets);
                        return Err(error);
                    }
                }
            }
        }
        crate::ProtocolFlavor::V2 => {
            if start == 0 {
                if let Some(ticket) = emit_v2(
                    inner,
                    &session_id,
                    v2::SessionUpdate::ConfigOptionUpdate(v2::ConfigOptionUpdate::new(
                        view.v2_options,
                    )),
                )? {
                    tickets.push(ticket);
                }
            }
        }
    }
    *inner.config_emit_at.lock().expect("config emit cursor") = (0, 0);
    *delivered = (config.revision, tickets.clone());
    Ok(tickets)
}

fn confirm_terminal_write(event: &SessionEvent, emitted: bool) {
    let mut leaf = event;
    while let SessionEvent::SubagentTranscript { event, .. } = leaf {
        leaf = event;
    }
    if let SessionEvent::ToolTerminalAvailable { written, .. } = leaf {
        written.confirm(if emitted {
            tools::TerminalPresentationStatus::Written
        } else {
            tools::TerminalPresentationStatus::Discarded
        });
    }
}

fn confirm_packet_terminal_writes(packet: &mut DequeuedEvent, emitted: bool) {
    confirm_terminal_write(&packet.event, emitted);
    if let Some(prepared) = packet.root_updates.as_mut() {
        let status = if emitted {
            tools::TerminalPresentationStatus::Written
        } else {
            tools::TerminalPresentationStatus::Discarded
        };
        for ack in prepared.value.terminal_refs.drain(..) {
            ack.confirm(status);
        }
    }
}

fn confirm_child_write(event: SessionEvent, emitted: bool) {
    confirm_terminal_write(&event, emitted);
    let mut receipts = Vec::new();
    let mut envelope = &event;
    while let SessionEvent::SubagentTranscript {
        written,
        event: inner,
        ..
    } = envelope
    {
        if let Some(receipt) = written {
            receipts.push(receipt.clone());
        }
        envelope = inner;
    }
    // The forwarding owner drops its payload before acknowledging Discarded;
    // its own dequeued reservation remains held until the caller confirms it.
    drop(event);
    for receipt in receipts {
        receipt.confirm(if emitted {
            shell::SubagentWriteStatus::Written
        } else {
            shell::SubagentWriteStatus::Discarded
        });
    }
}
