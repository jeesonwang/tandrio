//! One live ACP session. The history lease stays inside the chat actor.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::content::{ContentNormalizer, InputCapabilities, WireContent};
use agent_client_protocol::schema::{v1, v2};
use agent_client_protocol::RequestCancellation;
use async_trait::async_trait;
use chat::{ClientContentStore, PromptInsertError};
use shell::{
    EventWriteToken, SessionCommand, SessionEvent, SessionEventReceiver, SessionHandle, StopCause,
    TurnOutcome,
};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::error::{AcpResult, ProtocolError};
use crate::events::{V1Events, V2Events};
use crate::limits::ServerLimits;
use crate::resources::{OwnedResource, ResourceCleanupError, ResourceId, TurnLease};
use crate::sdk_transport::WriteTicket;
use crate::transport::{ConnectionId, OrderedOutbox, ResourceOwner, RpcToken};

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
}

impl Default for SessionPermit {
    fn default() -> Self {
        Self {
            id: Arc::new(Mutex::new(String::new())),
            subagents: Mutex::new(None),
        }
    }
}

impl SessionPermit {
    pub(crate) fn bind(&self, id: String) {
        if id.is_empty() || id == "pending" {
            return;
        }
        *self.id.lock().expect("session permit") = id;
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

#[derive(Clone)]
pub(crate) struct SessionLinks {
    pub notify: Arc<dyn Fn(&str, serde_json::Value) -> AcpResult<WriteTicket> + Send + Sync>,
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
    fn deref(&self) -> &T { &self.value }
}
struct RootBufferOwner {
    retained: shell::EventRetainedOwner,
    _item: protocol::ContentReservation,
}
fn root_buffer_owner(inner: &SessionInner, bytes: usize) -> AcpResult<RootBufferOwner> {
    let item = inner.links.content_budget.try_reserve(1, 0)
        .map_err(|_| ProtocolError::internal("root projection item budget exhausted"))?;
    let mut owner = shell::EventRetainedOwner::new(inner.handle.processing_admission());
    owner.prepare_storage(bytes).map_err(|_| ProtocolError::internal("root projection buffer budget exhausted"))?;
    Ok(RootBufferOwner { retained: owner, _item: item })
}
fn root_buffer<T>(value: T, mut owner: RootBufferOwner, bytes: usize) -> PaidBuffer<T> {
    owner.retained.replace(bytes);
    PaidBuffer { value, _owner: owner }
}
fn json_storage(value: &serde_json::Value) -> usize {
    let payload = match value {
        serde_json::Value::String(s) => s.capacity(),
        serde_json::Value::Array(values) => values.iter().fold(values.capacity().saturating_mul(std::mem::size_of::<serde_json::Value>()),
            |sum, value| sum.saturating_add(json_storage(value))),
        serde_json::Value::Object(values) => values.iter().fold(0usize,
            |sum, (key, value)| sum.saturating_add(128).saturating_add(key.capacity()).saturating_add(json_storage(value))),
        _ => 0,
    };
    std::mem::size_of::<serde_json::Value>().saturating_add(payload)
}
pub(crate) fn root_buffer_slot() -> usize {
    // One map key and up to two Vec/HashMap slots during geometric growth.
    2 * (std::mem::size_of::<PaidBuffer<serde_json::Value>>() + std::mem::size_of::<PendingNeutral>() + 128)
}

#[derive(Default)]
struct PendingNeutral {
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
    text: PaidBuffer<String>,
    id: String,
    history: FallbackHistory,
}
enum FallbackHistory {
    Unstarted,
    /// The original request/oneshot stays here when its poller is cancelled.
    InFlight(std::pin::Pin<Box<dyn std::future::Future<Output = AcpResult<()>> + Send>>),
    Complete(AcpResult<()>),
}

struct SessionInner {
    subagents: Mutex<Option<Arc<crate::subagents::SubagentProjection>>>,
    consumer_failure: Mutex<Option<ProtocolError>>,
    consumer_transport_pending: AtomicBool,
    failed_consumer: tokio::sync::Mutex<
        Option<(
            SessionEventReceiver,
            Vec<WriteTicket>,
            Option<VecDeque<DequeuedEvent>>,
        )>,
    >,
    live_ready: AtomicBool,
    live_notify: Notify,
    v1_active: Mutex<Option<mpsc::UnboundedSender<DequeuedEvent>>>,
    v1_pump_tx: Mutex<Option<mpsc::UnboundedSender<V1PumpCommand>>>,
    history_displays: Mutex<(Option<Arc<PaidBuffer<String>>>, Option<Arc<PaidBuffer<String>>>)>,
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
    events: Mutex<Option<SessionEventReceiver>>,
    busy: AtomicBool,
    prompt_lock: tokio::sync::Mutex<()>,
    turn_cancel: Mutex<CancellationToken>,
    generation: AtomicU64,
    active_generation: AtomicU64,
    links: SessionLinks,
    owner: ResourceOwner,
    replies: Mutex<HashMap<u64, PendingReply>>,
    replies_v2: Mutex<HashMap<u64, PendingV2>>,
    cancels_v2: Mutex<HashMap<u64, RequestCancellation>>,
    usage: Mutex<V1Events>,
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
    fallback_summary: Mutex<Option<PaidBuffer<String>>>,
    pending_neutral: Mutex<HashMap<String, PendingNeutral>>,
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
    Command(String),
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
    send: Box<
        dyn FnOnce(
                Result<v2::PromptResponse, ProtocolError>,
            ) -> Result<(), agent_client_protocol::Error>
            + Send,
    >,
}

struct TurnTickets {
    tickets: Vec<WriteTicket>,
    ack: oneshot::Sender<bool>,
}

enum TurnDone {
    Finished(TurnTickets),
    /// The idle update was not written. The prompt task must not `ReleaseTurn`.
    TerminalUnsent,
}

struct EventPump {
    waiters: Mutex<HashMap<String, oneshot::Sender<TurnDone>>>,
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
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        self.inner.turn_cancel.lock().expect("turn cancel").cancel();
        self.inner
            .handle
            .shutdown_subagents()
            .await
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        self.inner
            .handle
            .shutdown()
            .await
            .map_err(ProtocolError::internal)?;
        self.stop_event_pump().await;
        self.settle_terminated_children().await
    }

    async fn stop_event_pump(&self) {
        self.inner.pump_stop.cancel();
        if self.inner.pump.lock().expect("event pump").is_some() {
            loop {
                let done = self.inner.pump_done.notified();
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
                for item in held.drain(..) {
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
        self.clear_rewind_choice();
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        self.inner.turn_cancel.lock().expect("turn cancel").cancel();
        self.inner
            .handle
            .shutdown_subagents()
            .await
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        self.inner
            .handle
            .shutdown()
            .await
            .map_err(ProtocolError::internal)?;
        self.stop_event_pump().await;
        self.settle_terminated_children().await?;
        if !flush_pending_journal(&self.inner) {
            return Err(ProtocolError::internal(
                "history projection append not confirmed; retry close",
            ));
        }
        // An errored write barrier is not a receipt. Preserve the receiver and
        // its source guards on failure; a later close can confirm and retry.
        {
            let mut failed = self.inner.failed_consumer.lock().await;
            if self.inner.links.outbox.control().termination().is_some() {
                // The actor and physical writer are both finished. Discarding
                // the retained source is now failure cleanup, never Written.
                failed.take();
                self.inner
                    .consumer_transport_pending
                    .store(false, Ordering::SeqCst);
            } else if let Some((rx, tickets, held)) = failed.as_mut() {
                if let Some(held) = held {
                    // The actor sender is already stopped, so this scan cannot race
                    // another enqueue. Events that arrived during re-admit stay here.
                    while let Ok(event) = rx.try_recv() {
                        held.push_back(DequeuedEvent::new(
                            event,
                            rx.last_write_token(),
                            rx.processing_workspace(rx.last_write_token()),
                            rx.processing_presentation(rx.last_write_token()), rx.processing_source(rx.last_write_token()),
                        ));
                    }
                    admit_held_batch(self, &self.inner, rx, tickets, held).await;
                    if !held.is_empty() {
                        return Err(ProtocolError::internal(
                            "event consumer write shutdown not confirmed; retry close",
                        ));
                    }
                }
                self.inner
                    .links
                    .outbox
                    .barrier(tickets)
                    .await
                    .map_err(|_| {
                        ProtocolError::internal(
                            "event consumer write shutdown not confirmed; retry close",
                        )
                    })?;
                if !flush_pending_journal(&self.inner) {
                    return Err(ProtocolError::internal(
                        "history projection append not confirmed; retry close",
                    ));
                }
                failed.take();
            }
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
        *self.inner.history_displays.lock().expect("history displays") = (None, None);
        self.inner.history_turn.lock().expect("history turn").take();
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
        let projection = self
            .inner
            .subagents
            .lock()
            .expect("subagent projection")
            .clone();
        if let Some(projection) = projection {
            replay.update_count += projection.replay().await?;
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
        Self {
            inner: Arc::new(SessionInner {
                subagents: Mutex::new(None),
                consumer_failure: Mutex::new(None),
                consumer_transport_pending: AtomicBool::new(false),
                failed_consumer: tokio::sync::Mutex::new(None),
                live_ready: AtomicBool::new(false),
                live_notify: Notify::new(),
                v1_active: Mutex::new(None),
                v1_pump_tx: Mutex::new(None),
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
                events: Mutex::new(None),
                busy: AtomicBool::new(false),
                prompt_lock: tokio::sync::Mutex::new(()),
                turn_cancel: Mutex::new(CancellationToken::new()),
                generation: AtomicU64::new(0),
                active_generation: AtomicU64::new(0),
                links,
                owner,
                replies: Mutex::new(HashMap::new()),
                replies_v2: Mutex::new(HashMap::new()),
                cancels_v2: Mutex::new(HashMap::new()),
                usage: Mutex::new(usage),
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
        *self.inner.turn_cancel.lock().expect("turn cancel") = CancellationToken::new();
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
            let _ = self.submit_reply(rpc, Err(error), Vec::new());
        }
    }

    pub(crate) fn arm_v2(
        &self,
        rpc: RpcToken,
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
                send: Box::new(reply),
            },
        );
    }

    pub(crate) fn fail_v2(&self, rpc: RpcToken, error: ProtocolError) {
        self.inner
            .cancels_v2
            .lock()
            .expect("v2 cancels")
            .remove(&rpc.raw());
        if let Some(reply) = self
            .inner
            .replies_v2
            .lock()
            .expect("v2 replies")
            .remove(&rpc.raw())
        {
            let _ = (reply.send)(Err(error));
        }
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
        let intake = self.intake(&request.prompt);
        let turn_cancel = self.inner.turn_cancel.lock().expect("turn cancel").clone();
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
        let session_id = request.session_id.clone();
        if !matches!(intake, Intake::Prompt | Intake::Skill { .. }) {
            return self
                .drive_local_v1(rpc, &session_id, prompt_id, prepared, intake)
                .await;
        }
        let mut events = EventHold::take(&self.inner)?;
        let (accepted_rx, outcome_rx) = if let Intake::Skill { name, args } = intake {
            self.inner
                .handle
                .submit_skill_client(
                    prompt_id.clone(),
                    name,
                    args,
                    prepared.text,
                    prepared.client_submission,
                )
                .map_err(ProtocolError::internal)?
        } else {
            self.inner
                .handle
                .prompt_client_with_images(
                    prompt_id.clone(),
                    prepared.text,
                    prepared.images,
                    prepared.client_submission,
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
        match accepted_rx.await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return self
                    .finish(
                        rpc,
                        Err(ProtocolError::internal(error.to_string())),
                        Some(&mut events),
                        Vec::new(),
                    )
                    .await;
            }
            Err(_) => {
                return self
                    .finish(
                        rpc,
                        Err(ProtocolError::internal("prompt receipt closed")),
                        Some(&mut events),
                        Vec::new(),
                    )
                    .await;
            }
        }
        self.drive_turn(
            rpc,
            &session_id,
            &prompt_id,
            turn_cancel,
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
        let share = self.share_foreground()?;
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
        let intake = self.intake(&request.prompt);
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
                return Err(cancelled_error());
            }
            result = &mut preparation => result?,
        };
        if self.v2_cancelled(rpc) {
            prepared.client_submission.reclaim();
            return Err(cancelled_error());
        }
        if !matches!(intake, Intake::Prompt | Intake::Skill { .. }) {
            return self
                .drive_local_v2(rpc, share, message_id, prepared, intake)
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
            .insert(message_id.clone(), done_tx);
        let (accepted_rx, _outcome_rx) = if let Intake::Skill { name, args } = intake {
            self.inner
                .handle
                .submit_skill_client(
                    message_id.clone(),
                    name,
                    args,
                    prepared.text,
                    prepared.client_submission,
                )
                .map_err(ProtocolError::internal)?
        } else {
            self.inner
                .handle
                .prompt_client_with_images(
                    message_id.clone(),
                    prepared.text,
                    prepared.images,
                    prepared.client_submission,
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
            Ok(Err(PromptInsertError::NotInserted)) => {
                self.forget_waiter(&message_id);
                let error = if self.v2_cancelled(rpc) {
                    cancelled_error()
                } else {
                    ProtocolError::internal("prompt was not inserted")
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
        drop(gate);
        let rpc = RpcToken::fresh();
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
            let mut unconfirmed = None;
            loop {
                let ready = inner.live_notify.notified();
                if inner.live_ready.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {_ = ready=>{},_ = inner.pump_stop.cancelled()=>{drop(rx);inner.pump_finished.store(true,Ordering::SeqCst);inner.pump_done.notify_waiters();return;}}
            }
            loop {
                if inner.pump_stop.is_cancelled()
                    && inner.v1_active.lock().expect("v1 active").is_none()
                    && returned.is_empty()
                {
                    break;
                }
                let event = if let Some(event) = returned.pop_front() {
                    idle_pump.idle.store(false, Ordering::SeqCst);
                    Some(event)
                } else if let Ok(event) = rx.try_recv() {
                    idle_pump.idle.store(false, Ordering::SeqCst);
                    Some(DequeuedEvent::new(
                        event,
                        rx.last_write_token(),
                        rx.processing_workspace(rx.last_write_token()),
                            rx.processing_presentation(rx.last_write_token()), rx.processing_source(rx.last_write_token()),
                    ))
                } else {
                    idle_pump.idle.store(true, Ordering::SeqCst);
                    idle_pump.idle_notify.notify_waiters();
                    tokio::select! {biased;
                        command=commands.recv()=>{match command{Some(V1PumpCommand::Finished(tokens))=>{if unconfirmed.is_none(){for token in tokens{rx.finish_write_token(token);}}},Some(V1PumpCommand::Unconfirmed{tickets,pending})=>{merge_tickets(&mut unconfirmed,tickets);returned.extend(pending);break;},Some(V1PumpCommand::Returned(events))=>returned.extend(events),None=>break,}continue;},
                        _=inner.pump_stop.cancelled(),if inner.v1_active.lock().expect("v1 active").is_none()=>break,
                        event=rx.recv(),if !stream_closed=>{if event.is_none(){stream_closed=true;inner.v1_active.lock().expect("v1 active").take();}event.map(|event|DequeuedEvent::new(event, rx.last_write_token(), rx.processing_workspace(rx.last_write_token()), rx.processing_presentation(rx.last_write_token()), rx.processing_source(rx.last_write_token())))},
                    }
                };
                if event.is_some() {
                    idle_pump.idle.store(false, Ordering::SeqCst);
                }
                let Some(DequeuedEvent {
                    mut event, token, source: _source, ..
                }) = event
                else {
                    continue;
                };
                let stop =
                    protocol::with_content_workspace(rx.processing_workspace(token), async {
                        'event: {
                            if let SessionEvent::ForkBarrier { done } = &event {
                                if let Some(done) = done.lock().expect("fork barrier").take() {
                                    let _ = done.send(());
                                }
                                finish_token(&mut rx, token);
                                break 'event false;
                            }
                            match cell.project_child(&event, token, rx.processing_presentation(token).as_deref()).await {
                                Ok(Some((tickets, emitted))) => {
                                    if !flush_pending_journal(&inner) {
                                        consumer_fault(
                                            &inner,
                                            ProtocolError::internal(
                                                "child journal append not confirmed",
                                            ),
                                        );
                                        returned.push_back(DequeuedEvent::new(
                                            event,
                                            token,
                                            rx.processing_workspace(token),
                                        rx.processing_presentation(token), rx.processing_source(token),
                                        ));
                                        merge_tickets(&mut unconfirmed, tickets);
                                        break 'event true;
                                    }
                                    match inner.links.outbox.barrier(&tickets).await {
                                        Ok(()) => {
                                            let projection = inner
                                                .subagents
                                                .lock()
                                                .expect("subagent projection")
                                                .clone();
                                            if let Some(p) = projection {
                                                p.confirm_receipt(token).await;
                                            }
                                            confirm_child_write(event, emitted);
                                            finish_token(&mut rx, token)
                                        }
                                        Err(error) => {
                                            consumer_fault(&inner, error);
                                            merge_tickets(&mut unconfirmed, tickets);
                                            break 'event true;
                                        }
                                    }
                                    break 'event false;
                                }
                                Err(error) => {
                                    consumer_fault(&inner, error);
                                    let pending = cell.take_child_writes();
                                    if let Err(error) = inner.links.outbox.barrier(&pending).await {
                                        consumer_fault(&inner, error);
                                    }
                                    // Same as an inline emit failure: keep the envelope until
                                    // the suffix has a ticket. Do not Discard or finish early.
                                    returned.push_back(DequeuedEvent::new(
                                        event,
                                        token,
                                        rx.processing_workspace(token),
                                        rx.processing_presentation(token), rx.processing_source(token),
                                    ));
                                    merge_tickets(&mut unconfirmed, pending);
                                    break 'event true;
                                }
                                Ok(None) => {}
                            }
                            let active = inner.v1_active.lock().expect("v1 active").clone();
                            if let Some(active) = active {
                                match active.send(DequeuedEvent::new(
                                    event,
                                    token,
                                    rx.processing_workspace(token),
                                        rx.processing_presentation(token), rx.processing_source(token),
                                )) {
                                    Ok(()) => break 'event false,
                                    Err(error) => event = error.0.event,
                                }
                            }
                            if let Err(error) = prepare_root_event(&inner, &event) {
                                consumer_fault(&inner, error);
                                returned.push_back(DequeuedEvent::new(
                                    event,
                                    token,
                                    rx.processing_workspace(token),
                                        rx.processing_presentation(token), rx.processing_source(token),
                                ));
                                break 'event true;
                            }
                            let mut tickets = Vec::new();
                            let translated =
                                if let SessionEvent::ConfigCommitted { config } = &event {
                                    emit_config_once(&inner, config, crate::ProtocolFlavor::V1).map(
                                        |writes| {
                                            tickets.extend(writes);
                                            Vec::new()
                                        },
                                    )
                                } else {
                                    inner.usage.lock().expect("usage").translate(&event)
                                };
                            let mut failure = None;
                            match translated {
                                Ok(updates) => {
                                    for update in updates {
                                        match cell.emit(
                                            &v1::SessionId::new(inner.handle.session_id()),
                                            update,
                                        ) {
                                            Ok(Some(ticket)) => tickets.push(ticket),
                                            Ok(None) => {}
                                            Err(error) => {
                                                failure = Some(error);
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(error) => {
                                    tickets.extend(std::mem::take(
                                        &mut *inner
                                            .failed_config_tickets
                                            .lock()
                                            .expect("failed config tickets"),
                                    ));
                                    failure = Some(error);
                                }
                            }
                            if let Err(error) = commit_pending_fallbacks(&inner, &mut tickets).await
                            {
                                consumer_fault(&inner, error.clone());
                                failure = Some(error);
                            }
                            let emit_failed = failure.is_some();
                            if let Some(error) = failure.as_ref() {
                                consumer_fault(&inner, error.clone());
                            }
                            if !emit_failed && !flush_pending_journal(&inner) {
                                consumer_fault(
                                    &inner,
                                    ProtocolError::internal(
                                        "history projection persistence failed",
                                    ),
                                );
                                if unconfirmed.is_none() {
                                    unconfirmed = Some(std::mem::take(&mut tickets));
                                }
                                break 'event true;
                            }
                            if let Err(error) = inner.links.outbox.barrier(&tickets).await {
                                consumer_fault(&inner, error.clone());
                                failure = Some(error);
                                merge_tickets(&mut unconfirmed, std::mem::take(&mut tickets));
                            }
                            if emit_failed {
                                let rejected =
                                    matches!(event, SessionEvent::ConfigCommitted { .. })
                                        && failure.as_ref().is_some_and(|error| {
                                            error
                                                .message
                                                .contains("injected config notification rejection")
                                        });
                                if rejected {
                                    // The one-shot fault is already consumed. Re-admit would
                                    // deliver the mode update and leave the connection open.
                                    (inner.links.close_connection)();
                                    if unconfirmed.is_none() {
                                        unconfirmed = Some(std::mem::take(&mut tickets));
                                    }
                                    break 'event true;
                                }
                                // Keep this envelope, including updates that have no ticket
                                // yet, for the failure-exit admit. Do not finish the token
                                // and do not close the writer that still has to flush.
                                returned.push_back(DequeuedEvent::new(
                                    event,
                                    token,
                                    rx.processing_workspace(token),
                                        rx.processing_presentation(token), rx.processing_source(token),
                                ));
                                if unconfirmed.is_none() {
                                    unconfirmed = Some(std::mem::take(&mut tickets));
                                }
                                break 'event true;
                            }
                            if failure.is_some() {
                                break 'event true;
                            }
                            if unconfirmed.is_none() {
                                finish_token(&mut rx, token);
                            }
                            if let SessionEvent::TurnEnded { prompt_id, .. } = &event {
                                if let Some(waiter) = take_waiter(&inner, prompt_id) {
                                    let (ack_tx, ack_rx) = oneshot::channel();
                                    let done = TurnDone::Finished(TurnTickets {
                                        tickets: tickets.clone(),
                                        ack: ack_tx,
                                    });
                                    if waiter.send(done).is_ok() {
                                        let _ = ack_rx.await;
                                    }
                                } else if inner.v1_active.lock().expect("v1 active").is_none() {
                                    inner.handle.send(SessionCommand::ReleaseTurn {
                                        prompt_id: prompt_id.clone(),
                                    });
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
            let consumer_gone = inner.v1_active.lock().expect("v1 active").is_none();
            if unconfirmed.is_some() || consumer_gone {
                // A live consumer blocked in recv must observe sender-close and
                // drop its command sender; otherwise this drain waits forever.
                if unconfirmed.is_some() {
                    inner.v1_active.lock().expect("v1 active").take();
                }
                drain_v1_commands(&inner, &mut commands, &mut unconfirmed, &mut returned).await;
            }
            let mut parked = VecDeque::new();
            if unconfirmed.is_some() || !returned.is_empty() {
                parked = std::mem::take(&mut returned);
                if unconfirmed.is_some() {
                    while let Ok(event) = rx.try_recv() {
                        parked.push_back(DequeuedEvent::new(
                            event,
                            rx.last_write_token(),
                            rx.processing_workspace(rx.last_write_token()),
                            rx.processing_presentation(rx.last_write_token()), rx.processing_source(rx.last_write_token()),
                        ));
                    }
                }
                let mut tickets = unconfirmed.take().unwrap_or_default();
                admit_held_batch(&cell, &inner, &mut rx, &mut tickets, &mut parked).await;
                unconfirmed = Some(tickets);
            }
            inner.v1_active.lock().expect("v1 active").take();
            inner.v1_pump_tx.lock().expect("v1 pump").take();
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
        });
        Ok(())
    }

    async fn ensure_pump(&self) {
        let (pump, created) = self.start_pump();
        if !created {
            loop {
                let notified = pump.ready_notify.notified();
                if pump.ready.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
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
                if inner.live_ready.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {_ = ready=>{},_ = inner.pump_stop.cancelled()=>{drop(rx);inner.pump_finished.store(true,Ordering::SeqCst);inner.pump_done.notify_waiters();return;}}
            }
            let mut translator = V2Events::default();
            translator.set_cwd(inner.handle.cwd());
            translator.bind_processing(inner.handle.processing_admission());
            let mut tickets = Vec::new();
            let mut reads = Vec::new();
            let mut after_idle = false;
            let mut projection_failed = false;
            let mut child_unconfirmed = None;
            let mut child_held = VecDeque::new();
            let session_id = inner.handle.session_id();
            loop {
                let Some(event) = (tokio::select! {
                    biased;
                    _ = inner.pump_stop.cancelled() => None,
                    event = rx.recv() => event,
                }) else {
                    break;
                };
                let token = rx.last_write_token();
                let _source = rx.processing_source(token);
                let stop = protocol::with_content_workspace(rx.processing_workspace(token), async {
                    'event: {
                if let SessionEvent::ForkBarrier { done } = &event {
                    if let Some(done) = done.lock().expect("fork barrier").take() {
                        let _ = done.send(());
                    }
                    finish_token(&mut rx, token);
                    break 'event false;
                }
                match (SessionCell {
                    inner: inner.clone(),
                })
                .project_child(&event, token, rx.processing_presentation(token).as_deref())
                .await
                {
                    Ok(Some((child_tickets, emitted))) => {
                        if !flush_pending_journal(&inner) {
                            consumer_fault(
                                &inner,
                                ProtocolError::internal("child journal append not confirmed"),
                            );
                            child_held.push_back(DequeuedEvent::new(event, token, rx.processing_workspace(token), rx.processing_presentation(token), rx.processing_source(token)));
                            merge_tickets(&mut child_unconfirmed, child_tickets);
                            break 'event true;
                        }
                        if let Err(error) = inner.links.outbox.barrier(&child_tickets).await {
                            consumer_fault(&inner, error);
                            child_unconfirmed = Some(child_tickets);
                            break 'event true;
                        }
                        let projection =
                            inner.subagents.lock().expect("subagent projection").clone();
                        if let Some(p) = projection {
                            p.confirm_receipt(token).await;
                        }
                        confirm_child_write(event, emitted);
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
                        child_held.push_back(DequeuedEvent::new(event, token, rx.processing_workspace(token), rx.processing_presentation(token), rx.processing_source(token)));
                        merge_tickets(&mut child_unconfirmed, pending);
                        break 'event true;
                    }
                    Ok(None) => {}
                }
                if matches!(event, SessionEvent::PromptStarted { .. }) {
                    after_idle = false;
                    projection_failed = false;
                }
                if let Some(token) = token {
                    reads.push(token);
                }
                let ended = matches!(event, SessionEvent::TurnEnded { .. });
                let prompt_id = match &event {
                    SessionEvent::TurnEnded { prompt_id, .. } => Some(prompt_id.clone()),
                    _ => None,
                };
                let mut idle_required = false;
                let mut idle_sent = false;
                if let Err(error) = prepare_root_event(&inner, &event) {
                    projection_failed = true;
                    consumer_fault(&inner, error);
                }
                let prior_tickets = tickets.len();
                let translated = match &event {
                    SessionEvent::ConfigCommitted { config } => {
                        match emit_config_once(&inner, config, crate::ProtocolFlavor::V2) {
                            Ok(config_tickets) => {
                                tickets.extend(config_tickets);
                                Ok(Vec::new())
                            }
                            Err(error) => Err(error),
                        }
                    }
                    _ => translator.translate(&event),
                };
                match translated {
                    Ok(updates) => {
                        for update in updates {
                            let idle = is_idle_update(&update);
                            if idle {
                                idle_required = true;
                            }
                            match emit_v2(&inner, &session_id, update) {
                                Ok(Some(ticket)) => {
                                    if idle {
                                        idle_sent = true;
                                    }
                                    tickets.push(ticket);
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    projection_failed = true;
                                    if matches!(event, SessionEvent::CommandsChanged { .. }) {
                                        consumer_fault(&inner, error);
                                        child_held.push_back(DequeuedEvent::new(event, token, rx.processing_workspace(token), rx.processing_presentation(token), rx.processing_source(token)));
                                        child_unconfirmed = Some(std::mem::take(&mut tickets));
                                        break 'event true;
                                    }
                                }
                            }
                        }
                    }
                    Err(error) if matches!(&event, SessionEvent::ConfigCommitted { .. }) => {
                        // Preserve any admitted prefix; a projection error is
                        // not permission to refund another root event's source.
                        consumer_fault(&inner, error);
                        tickets.extend(std::mem::take(
                            &mut *inner
                                .failed_config_tickets
                                .lock()
                                .expect("failed config tickets"),
                        ));
                        if let Some(pump) = inner.pump.lock().expect("event pump").as_ref() {
                            for (_, waiter) in pump.waiters.lock().expect("pump waiters").drain() {
                                let _ = waiter.send(TurnDone::TerminalUnsent);
                            }
                        }
                        child_unconfirmed = Some(std::mem::take(&mut tickets));
                        // The committed update is already durable. A rejected
                        // notification must drop the transport; leaving it open
                        // lets the client treat the missing update as idle.
                        (inner.links.close_connection)();
                        break 'event true;
                    }
                    Err(error) if matches!(event, SessionEvent::CommandsChanged { .. }) => {
                        consumer_fault(&inner, error);
                        child_held.push_back(DequeuedEvent::new(event, token, rx.processing_workspace(token), rx.processing_presentation(token), rx.processing_source(token)));
                        child_unconfirmed = Some(std::mem::take(&mut tickets));
                        break 'event true;
                    }
                    Err(_) if ended => idle_required = true,
                    Err(_) => {}
                }
                if let Err(error) = commit_pending_fallbacks(&inner, &mut tickets).await {
                    projection_failed = true;
                    consumer_fault(&inner, error);
                }
                if !flush_pending_journal(&inner) {
                    consumer_fault(
                        &inner,
                        ProtocolError::internal("history projection persistence failed"),
                    );
                    child_unconfirmed = Some(std::mem::take(&mut tickets));
                    break 'event true;
                }
                if matches!(event, SessionEvent::CommandsChanged { .. }) {
                    if let Err(error) = release_written(&inner, &mut rx, &mut tickets, &mut reads).await {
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
                    let terminal_ok = (!idle_required || idle_sent) && !projection_failed;
                    if terminal_ok {
                        if let Some(prompt_id) = prompt_id {
                            let (ack_tx, ack_rx) = oneshot::channel();
                            let done = TurnDone::Finished(TurnTickets {
                                tickets: tickets.clone(),
                                ack: ack_tx,
                            });
                            let confirmed = if let Some(waiter) = take_waiter(&inner, &prompt_id) {
                                if waiter.send(done).is_ok() {
                                    tokio::select! { ack = ack_rx => ack.unwrap_or(false), _ = inner.pump_stop.cancelled() => false }
                                } else {
                                    false
                                }
                            } else {
                                // Native/local producers have no SDK waiter. Keep
                                // their tokens and tickets in this pump while the
                                // next idle control update is admitted; its batch
                                // barrier (or close) confirms this prefix too.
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
                            release_written(&inner, &mut rx, &mut tickets, &mut reads).await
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
                } else if after_idle && tickets.len() == prior_tickets {
                    // A no-output queue/control event cannot flush or refund the
                    // retained Native root prefix. Discard only this payload.
                    drop(event);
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
                }).await;
                if stop {
                    break;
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
            if let Some(pump) = inner.pump.lock().expect("event pump").as_ref() {
                for (_, waiter) in pump.waiters.lock().expect("pump waiters").drain() {
                    let _ = waiter.send(TurnDone::TerminalUnsent);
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
        });
        loop {
            let notified = pump.ready_notify.notified();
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
        (reply.send)(result).map_err(|error| ProtocolError::internal(error.to_string()))
    }

    async fn drive_turn(
        &self,
        rpc: RpcToken,
        session_id: &v1::SessionId,
        prompt_id: &str,
        turn_cancel: CancellationToken,
        outcome_rx: oneshot::Receiver<TurnOutcome>,
        events: &mut EventHold<'_>,
    ) -> AcpResult<()> {
        let outcome_rx = outcome_rx;
        tokio::pin!(outcome_rx);
        let mut outcome = None;
        let mut ended = None;
        let mut cause = None;
        let mut tickets = Vec::new();
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            if outcome.is_some() && ended.is_some() {
                break;
            }
            tokio::select! {
                biased;
                result = outcome_rx.as_mut(), if outcome.is_none() => {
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
                    let Some(event) = event else {
                        return self.finish(
                            rpc,
                            Err(ProtocolError::internal("session actor closed")),
                            Some(events),
                            tickets,
                        ).await;
                    };

                    let result = protocol::with_content_workspace(events.workspace.clone(), async {
                    match &event {
                        SessionEvent::Stopped { prompt_id: id, cause: stopped }
                            if id == prompt_id =>
                        {
                            cause = Some(stopped.clone());
                        }
                        SessionEvent::TurnEnded { prompt_id: id, outcome: turn }
                            if id == prompt_id =>
                        {
                            ended = Some(turn.clone());
                        }
                        _ => {}
                    }
                    let updates = match {
                        if let SessionEvent::ConfigCommitted { config } = &event {
                            match emit_config_once(&self.inner, config, crate::ProtocolFlavor::V1) {
                                Ok(config_tickets) => { tickets.extend(config_tickets); Ok(Vec::new()) },
                                Err(error) => Err(error),
                            }
                        } else {
                            let mut usage = self.inner.usage.lock().expect("usage");
                            usage.translate(&event)
                        }
                    } {
                        Ok(updates) => updates,
                        Err(error) => {
                            tickets.extend(std::mem::take(&mut *self.inner.failed_config_tickets.lock().expect("failed config tickets")));
                            return Err(error);
                        }
                    };
                    if let Err(error) = prepare_root_event(&self.inner, &event) {
                        return Err(error);
                    }
                    for update in updates {
                        match self.emit(session_id, update) {
                            Ok(Some(ticket)) => tickets.push(ticket),
                            Ok(None) => {}
                            Err(error) => {
                                return Err(error);
                            }
                        }
                    }
                    if !flush_pending_journal(&self.inner) {
                        let error = ProtocolError::internal("history projection persistence failed");
                        consumer_fault(&self.inner, error.clone());
                        return Err(error);
                    }
                    if let Err(error) = commit_pending_fallbacks(&self.inner, &mut tickets).await {
                        return Err(error);
                    }
                        Ok(())
                    }).await;
                    if let Err(error) = result {
                        return self.finish(rpc, Err(error), Some(events), tickets).await;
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
        update: v1::SessionUpdate,
    ) -> AcpResult<Option<WriteTicket>> {
        let note = v1::SessionNotification::new(session_id.clone(), update);
        let params = serde_json::to_value(&note)
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        if !forward_update(&self.inner, &params["update"]) {
            return Ok(None);
        }
        let plan_id = if params["update"]["sessionUpdate"] == "plan" {
            Some(crate::projection::plan_identity(
                &self.inner.handle.session_path(), self.inner.history_epoch.load(Ordering::SeqCst),
            )?)
        } else { None };
        let displays = self.inner.history_displays.lock().expect("history displays");
        let display_id = plan_id.as_deref().or_else(|| match params["update"]["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => displays.0.as_ref().map(|id| id.value.as_str()),
            Some("agent_thought_chunk") => displays.1.as_ref().map(|id| id.value.as_str()),
            _ => None,
        });
        let row = prepare_public_journal(
            &self.inner, crate::ProtocolFlavor::V1, display_id, &params["update"],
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
                events.finish_all();
            } else {
                events.unconfirmed(tickets.clone());
            }
        }
        if let Err(error) = barrier {
            consumer_fault(&self.inner, error.clone());
            self.submit_reply(rpc, Err(error.clone()), tickets)?;
            return Err(error);
        }
        let _gate = self.inner.links.response_gate.lock().await;
        let ticket = self.submit_reply(rpc, result, Vec::new())?;
        drop(_gate);
        self.inner.links.outbox.written(ticket).await
    }

    fn submit_reply(
        &self,
        rpc: RpcToken,
        result: Result<v1::PromptResponse, ProtocolError>,
        mut tickets: Vec<WriteTicket>,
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
        if let Err(error) = self.send_reply(rpc, result) {
            self.inner.links.outbox.release_unsent(ticket);
            return Err(error);
        }
        tickets.push(ticket);
        self.receipt_service()?.submit_receipt(rpc, tickets);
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

    fn intake(&self, blocks: &[serde_json::Value]) -> Intake {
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
        match crate::commands::resolve_line(&text, &self.inner.handle.skills_status()) {
            crate::commands::LineKind::Prompt => Intake::Prompt,
            crate::commands::LineKind::Local(command) => {
                if matches!(
                    command,
                    shell::slash_commands::SlashCommand::Exit
                        | shell::slash_commands::SlashCommand::Delete
                ) {
                    self.arm_lifecycle_hold();
                }
                Intake::Command(text)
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
        let bytes = shell::slash_commands::command_catalog_bytes(shell::slash_commands::command_fields(catalog.skills(), None));
        let _source = self.inner.links.content_budget.try_reserve(0, bytes)
            .map_err(|_| ProtocolError::internal("command catalog budget exhausted"))?;
        let count = shell::slash_commands::command_fields(catalog.skills(), None).count();
        let mut commands = Vec::with_capacity(count);
        commands.extend(shell::slash_commands::command_fields(catalog.skills(), None).map(shell::slash_commands::AvailableCommand::from_fields));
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

    fn register_turn_wait(&self, prompt_id: &str) -> AcpResult<oneshot::Receiver<TurnDone>> {
        let (done_tx, done_rx) = oneshot::channel();
        let Some(pump) = self.inner.pump.lock().expect("event pump").clone() else {
            return Err(ProtocolError::internal("session event pump unavailable"));
        };
        pump.waiters
            .lock()
            .expect("pump waiters")
            .insert(prompt_id.to_string(), done_tx);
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
        let echo_done = self.register_turn_wait(&prompt_id)?;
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
                return Err(ProtocolError::invalid_request("prompt was not inserted"))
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
        let run_done = match self.register_turn_wait(&run_id) {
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
        session_id: &v1::SessionId,
        prompt_id: String,
        prepared: crate::content::PreparedPrompt,
        intake: Intake,
    ) -> AcpResult<()> {
        let accepted = self
            .inner
            .handle
            .insert_local_client(
                prompt_id.clone(),
                prepared.text.clone(),
                prepared.client_submission,
            )
            .map_err(ProtocolError::internal)?;
        match accepted.await {
            Ok(Ok(_)) => {}
            Ok(Err(chat::PromptInsertError::NotInserted)) => {
                self.clear_lifecycle_hold();
                return self
                    .finish(
                        rpc,
                        Err(ProtocolError::internal("prompt was not inserted")),
                        None,
                        Vec::new(),
                    )
                    .await;
            }
            Ok(Err(chat::PromptInsertError::CommitUnknown)) | Err(_) => {
                let _ = self.inner.handle.seal_uncertain_receipt().await;
                (self.inner.links.close_connection)();
                return Ok(());
            }
        }
        let mut events = EventHold::take(&self.inner)?;
        let executed = self.execute_intake(&prompt_id, intake).await;
        let (text, deferred, mut failed) = match executed {
            Ok(result) => (result.text(), result.after_flush, None),
            Err(error) => (error.message.clone(), None, Some(error)),
        };
        let finished = self
            .inner
            .handle
            .finish_local(prompt_id.clone(), text)
            .map_err(ProtocolError::internal)?;
        let _ = finished.await;
        let mut tickets = Vec::new();
        loop {
            let Some(event) = recv_event(&mut events).await else {
                break;
            };
            let stop = protocol::with_content_workspace(events.workspace.clone(), async {
                'event: {
            let ended = matches!(event, SessionEvent::TurnEnded { prompt_id: ref id, .. } if id == &prompt_id);
            if let Err(error) = prepare_root_event(&self.inner, &event) {
                if failed.is_none() {
                    failed = Some(error);
                }
            }
            let updates = self
                .inner
                .usage
                .lock()
                .expect("usage")
                .translate(&event)
                .unwrap_or_default();
            for update in updates {
                if let Ok(Some(ticket)) = self.emit(session_id, update) {
                    tickets.push(ticket);
                }
            }
            if let Err(error) = commit_pending_fallbacks(&self.inner, &mut tickets).await {
                if failed.is_none() {
                    failed = Some(error);
                }
            }
            if !flush_pending_journal(&self.inner) {
                let error = ProtocolError::internal("history projection persistence failed");
                consumer_fault(&self.inner, error.clone());
                failed = Some(error);
                break 'event true;
            }
            if ended {
                break 'event true;
            }                    false
                }
            }).await;
            if stop {
                break;
            }
        }
        let undelivered_terminal = failed.as_ref().is_some_and(compaction_terminal_undelivered);
        let response = self
            .finish(
                rpc,
                failed.map_or(Ok(v1::PromptResponse::new(v1::StopReason::EndTurn)), Err),
                Some(&mut events),
                tickets,
            )
            .await;
        if undelivered_terminal {
            (self.inner.links.close_connection)();
        }
        drop(events);
        if response.is_err() {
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
        prepared: crate::content::PreparedPrompt,
        intake: Intake,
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
            .insert(message_id.clone(), done_tx);
        let accepted = self
            .inner
            .handle
            .insert_local_client(
                message_id.clone(),
                prepared.text.clone(),
                prepared.client_submission,
            )
            .map_err(ProtocolError::internal)?;
        share.started.store(true, Ordering::SeqCst);
        match accepted.await {
            Ok(Ok(accepted)) => {
                self.reply_v2(rpc, Ok(v2::PromptResponse::new(accepted.message_id)))?;
            }
            Ok(Err(chat::PromptInsertError::NotInserted)) => {
                self.clear_lifecycle_hold();
                self.forget_waiter(&message_id);
                self.reply_v2(rpc, Err(ProtocolError::internal("prompt was not inserted")))?;
                share.finish();
                return Ok(());
            }
            Ok(Err(chat::PromptInsertError::CommitUnknown)) => {
                self.forget_waiter(&message_id);
                self.abandon_v2(rpc);
                (self.inner.links.close_connection)();
                share.hold_unfinished();
                return Ok(());
            }
            Err(_) => {
                self.forget_waiter(&message_id);
                self.reply_v2(rpc, Err(ProtocolError::internal("prompt receipt closed")))?;
                share.hold_unfinished();
                return Ok(());
            }
        }
        let executed = self.execute_intake(&message_id, intake).await;
        let (text, deferred, failed) = match executed {
            Ok(result) => (result.text(), result.after_flush, false),
            Err(error) => (error.message.clone(), None, true),
        };
        let undelivered_terminal = failed && text.contains(shell::COMPACTION_TERMINAL_UNDELIVERED);
        if let Ok(finished) = self.inner.handle.finish_local(message_id.clone(), text) {
            let _ = finished.await;
        }
        let written = match done_rx.await {
            Ok(TurnDone::Finished(done)) => {
                share.submitted(&done.tickets);
                let barrier = self.inner.links.outbox.barrier(&done.tickets).await;
                let _ = done.ack.send(barrier.is_ok());
                barrier
            }
            _ => Err(ProtocolError::internal(
                "local command terminal was not written",
            )),
        };
        if let Err(error) = written {
            self.compensate_deferred(deferred).await;
            self.inner.handle.release_local(message_id, false);
            share.hold_unfinished();
            return Err(error);
        }
        if failed {
            if undelivered_terminal {
                (self.inner.links.close_connection)();
            }
            self.inner.handle.release_local(message_id, false);
            share.finish();
            return Ok(());
        }
        self.finish_deferred(message_id, deferred).await;
        share.finish();
        Ok(())
    }

    async fn execute_intake(
        &self,
        _prompt_id: &str,
        intake: Intake,
    ) -> AcpResult<crate::commands::CommandResult> {
        let executor =
            crate::commands::CommandExecutor::new(std::sync::Arc::new(self.command_lifecycle()));
        match intake {
            Intake::Command(text) => executor.execute(&text, self).await,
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

struct DequeuedEvent {
    event: SessionEvent,
    token: Option<EventWriteToken>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    presentation: Option<Arc<shell::EventPresentation>>,
    source: Option<Arc<shell::PresentationSource>>,
    /// Exact admitted prefix, owned here across cancellation of close.
    writes: Vec<WriteTicket>,
    admitted: bool,
}
impl DequeuedEvent {
    fn new(
        event: SessionEvent,
        token: Option<EventWriteToken>,
        workspace: Option<Arc<protocol::ContentWorkspace>>,
        presentation: Option<Arc<shell::EventPresentation>>,
        source: Option<Arc<shell::PresentationSource>>,
    ) -> Self {
        Self {
            event,
            token,
            workspace,
            presentation,
            source,
            writes: Vec::new(),
            admitted: false,
        }
    }
}

struct EventHold<'a> {
    slot: &'a Mutex<Option<mpsc::UnboundedSender<DequeuedEvent>>>,
    rx: Option<mpsc::UnboundedReceiver<DequeuedEvent>>,
    pump: mpsc::UnboundedSender<V1PumpCommand>,
    reads: Vec<EventWriteToken>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    source: Option<Arc<shell::PresentationSource>>,
    failed: Option<Vec<WriteTicket>>,
}

enum V1PumpCommand {
    Finished(Vec<EventWriteToken>),
    Returned(Vec<DequeuedEvent>),
    /// One failure command: tickets already admitted, plus envelopes dequeued
    /// into this consumer but not yet read. Splitting them lets the pump exit
    /// on the tickets and drop the envelopes.
    Unconfirmed {
        tickets: Vec<WriteTicket>,
        pending: Vec<DequeuedEvent>,
    },
}

impl<'a> EventHold<'a> {
    fn take(inner: &'a SessionInner) -> AcpResult<Self> {
        let mut active = inner.v1_active.lock().expect("v1 active");
        if active.is_some() {
            return Err(ProtocolError::invalid_request(
                "session event turn already active",
            ));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        *active = Some(tx);
        let pump = inner
            .v1_pump_tx
            .lock()
            .expect("v1 pump")
            .clone()
            .ok_or_else(|| ProtocolError::internal("session consumer unavailable"))?;
        Ok(Self {
            slot: &inner.v1_active,
            rx: Some(rx),
            pump,
            reads: Vec::new(),
            workspace: None,
            source: None,
            failed: None,
        })
    }

    fn finish_all(&mut self) {
        let _ = self
            .pump
            .send(V1PumpCommand::Finished(std::mem::take(&mut self.reads)));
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
        // Dropping a turn consumer is not an ACK. Read tokens stay with the
        // receiver; unread envelopes return with their original token intact.
        self.slot.lock().expect("v1 active").take();
        let mut pending = Vec::new();
        if let Some(mut rx) = self.rx.take() {
            while let Ok(event) = rx.try_recv() {
                pending.push(event);
            }
        }
        if let Some(tickets) = self.failed.take() {
            let _ = self
                .pump
                .send(V1PumpCommand::Unconfirmed { tickets, pending });
        } else if !pending.is_empty() {
            let _ = self.pump.send(V1PumpCommand::Returned(pending));
        }
    }
}

struct V2Foreground {
    slot: Option<SlotGuard>,
    inflight: usize,
}

impl Default for V2Foreground {
    fn default() -> Self {
        Self {
            slot: None,
            inflight: 0,
        }
    }
}

#[cfg(test)]
#[path = "session_receipt_tests.rs"]
mod receipt_owner_tests;

struct ForegroundShare {
    inner: Arc<SessionInner>,
    service: crate::session_lifecycle::ServiceLink,
    rpc: RpcToken,
    started: AtomicBool,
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
            if self.started.load(Ordering::SeqCst) {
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

fn is_idle_update(update: &v2::SessionUpdate) -> bool {
    matches!(
        update,
        v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(_))
    )
}

fn take_waiter(inner: &SessionInner, prompt_id: &str) -> Option<oneshot::Sender<TurnDone>> {
    inner
        .pump
        .lock()
        .expect("event pump")
        .as_ref()
        .and_then(|pump| pump.waiters.lock().expect("pump waiters").remove(prompt_id))
}

fn merge_tickets(slot: &mut Option<Vec<WriteTicket>>, tickets: Vec<WriteTicket>) {
    slot.get_or_insert_with(Vec::new).extend(tickets);
}

/// Read every command still queued for this pump. The session sender clone is
/// dropped first so the channel closes once the turn consumer drops its clone.
async fn drain_v1_commands(
    inner: &SessionInner,
    commands: &mut mpsc::UnboundedReceiver<V1PumpCommand>,
    unconfirmed: &mut Option<Vec<WriteTicket>>,
    returned: &mut std::collections::VecDeque<DequeuedEvent>,
) {
    inner.v1_pump_tx.lock().expect("v1 pump").take();
    loop {
        match commands.recv().await {
            Some(V1PumpCommand::Finished(_)) => {}
            Some(V1PumpCommand::Unconfirmed { tickets, pending }) => {
                merge_tickets(unconfirmed, tickets);
                returned.extend(pending);
            }
            Some(V1PumpCommand::Returned(events)) => returned.extend(events),
            None => break,
        }
    }
}

/// Complete one exact envelope at a time. Both the source and its full
/// admitted ticket set remain in the persistent front across every await.
/// Only Written plus journal confirmation permits pop/drop/finish_token.
async fn admit_held_batch(
    cell: &SessionCell,
    inner: &SessionInner,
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
                admit_held_root(cell, inner, &item.event, token, item.presentation.as_deref(), &mut item.writes),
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
        // No suspension between removing the exact owner and retiring its token.
        drop(held.pop_front());
        finish_token(rx, token);
    }
}

/// Enqueue one dequeued envelope. The caller's write token stays charged until
/// the saved ticket set's barrier succeeds.
async fn admit_held_root(
    cell: &SessionCell,
    inner: &SessionInner,
    event: &SessionEvent,
    token: Option<EventWriteToken>,
    presentation: Option<&shell::EventPresentation>,
    tickets: &mut Vec<WriteTicket>,
) -> bool {
    if let SessionEvent::ForkBarrier { done } = &event {
        if let Some(done) = done.lock().expect("fork barrier").take() {
            let _ = done.send(());
        }
        return true;
    }
    match cell.project_child(&event, token, presentation).await {
        Ok(Some((writes, _emitted))) => {
            *tickets = writes;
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
            tickets.extend(cell.take_child_writes());
            return false;
        }
        Ok(None) => {
            // v2 root events are not v1 updates. Dropping one here only
            // releases it with the receiver, which is what close already did.
            if inner.protocol_v2.load(Ordering::SeqCst) {
                return true;
            }
        }
    }
    if let Err(error) = prepare_root_event(inner, &event) {
        consumer_fault(inner, error);
        return false;
    }
    let translated = if let SessionEvent::ConfigCommitted { config } = &event {
        emit_config_once(inner, config, crate::ProtocolFlavor::V1).map(|writes| {
            tickets.extend(writes);
            Vec::new()
        })
    } else {
        inner.usage.lock().expect("usage").translate(&event)
    };
    match translated {
        Ok(updates) => {
            for update in updates {
                match cell.emit(&v1::SessionId::new(inner.handle.session_id()), update) {
                    Ok(Some(ticket)) => tickets.push(ticket),
                    Ok(None) => {}
                    Err(error) => {
                        consumer_fault(inner, error);
                        return false;
                    }
                }
            }
        }
        Err(error) => {
            tickets.extend(std::mem::take(
                &mut *inner
                    .failed_config_tickets
                    .lock()
                    .expect("failed config tickets"),
            ));
            consumer_fault(inner, error);
            return false;
        }
    }
    if let Err(error) = commit_pending_fallbacks(&cell.inner, tickets).await {
        consumer_fault(inner, error);
        return false;
    }
    true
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
            inner.history_epoch.load(Ordering::SeqCst)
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
    let finished_normally = matches!(outcome, TurnOutcome::Completed { .. } | TurnOutcome::Empty);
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
        self.close()
            .await
            .map(|_| ())
            .map_err(|error| ResourceCleanupError::new(ResourceId::raw_zero(), error.message))
    }
}

async fn recv_event(events: &mut EventHold<'_>) -> Option<SessionEvent> {
    match events.rx.as_mut() {
        Some(rx) => {
            let DequeuedEvent {
                event,
                token,
                workspace,
                source,
                ..
            } = rx.recv().await?;
            events.workspace = workspace;
            events.source = source;
            if let Some(token) = token {
                events.reads.push(token);
            }
            Some(event)
        }
        None => None,
    }
}

async fn sleep_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

/// Dedupe direct idle updates against the same actor event retained for the
/// next prompt. Emission and the claim share one short synchronous lock.
fn consumer_fault(inner: &SessionInner, error: ProtocolError) {
    let mut failure = inner.consumer_failure.lock().expect("consumer failure");
    if failure.is_none() {
        *failure = Some(error);
    }
    drop(failure);
    inner.closed.store(true, Ordering::SeqCst);
    inner.cancel.cancel();
    inner.turn_cancel.lock().expect("turn cancel").cancel();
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
                epoch: inner.history_epoch.load(Ordering::SeqCst),
                flavor,
                turn_id: turn_id.as_ref().map_or("", |id| id.value.as_str()),
                display_id,
                before_assistant: Some(inner.history_before_assistant.load(Ordering::SeqCst)),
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
    let bytes = id.len().saturating_add(std::mem::size_of::<PaidBuffer<String>>() + 2 * std::mem::size_of::<usize>());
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
            inner.history_epoch.store(source.history_epoch, Ordering::SeqCst);
        }
        SessionEvent::PromptStarted { prompt_id, .. } => {
            let mut turn = inner.history_turn.lock().expect("history turn");
            if turn.as_ref().is_none_or(|old| old.value != *prompt_id) {
                *turn = Some(retained_identity(inner, prompt_id)?);
            }
            inner.history_before_assistant.store(0, Ordering::SeqCst);
        }
        SessionEvent::HistoryPosition { before_assistant_ordinal } => {
            inner.history_before_assistant.store(*before_assistant_ordinal, Ordering::SeqCst);
        }
        _ => {}
    }
    Ok(())
}

fn prepare_root_event(inner: &SessionInner, event: &SessionEvent) -> AcpResult<()> {
    retain_root_history(inner, event)?;
    if !matches!(event, SessionEvent::CompactionStarted { .. } | SessionEvent::CompactionSummary { .. } | SessionEvent::CompactionFinished { .. }) {
        return queue_notice_fallback(inner, event);
    }
    if let SessionEvent::CompactionFinished { id, epoch, .. } = event {
        let mut pending = inner.pending_neutral.lock().expect("neutral compaction");
        let entry = pending_neutral_entry(inner, &mut pending, id)?;
        if entry.rows.is_none() {
            let terminal = prepare_neutral_body(inner, event)?;
            let mut rows = VecDeque::new();
            if let Some(start) = entry.start.take() {
                rows.push_back(PendingNeutralRow { body: start, prepared: None });
            }
            rows.extend(entry.parts.drain(..).map(|body| PendingNeutralRow { body, prepared: None }));
            rows.push_back(PendingNeutralRow { body: terminal, prepared: None });
            entry.rows = Some(rows);
            entry.epoch = Some(*epoch);
        }
        if entry.epoch != Some(*epoch) {
            return Err(ProtocolError::internal("compaction recovery epoch mismatch"));
        }
        let session = inner.handle.session_path();
        let rows = entry.rows.as_mut().expect("sealed neutral group");
        while let Some(row) = rows.front_mut() {
            if row.prepared.is_none() {
                row.prepared = Some(inner.pending_journal.prepare_neutral(&session, *epoch, &row.body)?);
            }
            if crate::projection::consume_neutral_journal_fault(&session) {
                return Err(ProtocolError::internal("injected history projection failure"));
            }
            inner.pending_journal.append_prepared(&session, row.prepared.as_ref().unwrap())?;
            rows.pop_front();
        }
        queue_compaction_fallback(inner, event)?;
        pending.remove(id);
        return Ok(());
    }
    let body = prepare_neutral_body(inner, event)?;
    let id = body["id"].as_str().unwrap_or_default();
    let mut pending = inner.pending_neutral.lock().expect("neutral compaction");
    let entry = pending_neutral_entry(inner, &mut pending, id)?;
    if entry.rows.is_some() {
        return Err(ProtocolError::internal("compaction group already sealed"));
    }
    if matches!(event, SessionEvent::CompactionStarted { .. }) {
        entry.start = Some(body);
    } else {
        entry.parts.push(body);
    }
    queue_compaction_fallback(inner, event)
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
        pending.insert(id.to_owned(), PendingNeutral { _key_owner: Some(owner), ..Default::default() });
    }
    Ok(pending.get_mut(id).expect("prepared neutral key"))
}

fn prepare_neutral_body(inner: &SessionInner, event: &SessionEvent) -> AcpResult<PaidBuffer<serde_json::Value>> {
    let slot = root_buffer_slot();
    let owner = root_buffer_owner(inner, crate::subagents::event_allocation_bound(event, inner.links.content_budget.snapshot().max_bytes).saturating_add(slot))?;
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

fn queue_compaction_fallback(inner: &SessionInner, event: &SessionEvent) -> AcpResult<()> {
    if client_observability(inner).compaction { return Ok(()); }
    match event {
        SessionEvent::CompactionSummary { text, op: shell::CompactionSummaryOp::Replace, .. } => {
            let bytes = text.len().saturating_add(root_buffer_slot());
            let owner = root_buffer_owner(inner, bytes)?;
            *inner.fallback_summary.lock().expect("fallback summary") = Some(root_buffer(text.clone(), owner, bytes));
        }
        SessionEvent::CompactionFinished { status, error, .. } => {
            let mut summary = inner.fallback_summary.lock().expect("fallback summary");
            let word = match status {
                shell::CompactionTerminal::Completed => "completed",
                shell::CompactionTerminal::Failed => "failed",
                shell::CompactionTerminal::Cancelled => "cancelled",
            };
            let length = "Compaction ".len().saturating_add(word.len()).saturating_add(1)
                .saturating_add(error.as_ref().map_or(0, |s| s.len().saturating_add(1)))
                .saturating_add(summary.as_ref().map_or(0, |s| s.len().saturating_add(2)));
            let bytes = length.saturating_add(root_buffer_slot());
            let owner = root_buffer_owner(inner, bytes)?;
            let mut text = String::with_capacity(length);
            text.push_str("Compaction "); text.push_str(word); text.push('.');
            if let Some(error) = error.as_ref().filter(|error| !error.is_empty()) { text.push(' '); text.push_str(error); }
            if let Some(summary) = summary.as_ref().filter(|summary| !summary.is_empty()) { text.push_str("\n\n"); text.push_str(summary); }
            summary.take();
            queue_fallback(inner, root_buffer(text, owner, bytes));
        }
        _ => {}
    }
    Ok(())
}

fn queue_notice_fallback(inner: &SessionInner, event: &SessionEvent) -> AcpResult<()> {
    if !client_observability(inner).notices && matches!(event, SessionEvent::ImagesOmitted) {
        const TEXT: &str = "Images omitted for this model.";
        let bytes = TEXT.len().saturating_add(root_buffer_slot());
        let owner = root_buffer_owner(inner, bytes)?;
        queue_fallback(inner, root_buffer(TEXT.to_owned(), owner, bytes));
    }
    Ok(())
}

fn queue_fallback(inner: &SessionInner, text: PaidBuffer<String>) {
    // Its fixed-size identifier and entry slots are included in root_buffer_slot.
    let id = format!("fallback-{}", inner.messages.fetch_add(1, Ordering::SeqCst) + 1);
    inner.pending_fallback.lock().expect("fallback").push_back(PendingFallback {
        text, id, history: FallbackHistory::Unstarted,
    });
}

async fn commit_pending_fallbacks(
    inner: &Arc<SessionInner>,
    tickets: &mut Vec<WriteTicket>,
) -> AcpResult<()> {
    loop {
        let available = std::future::poll_fn(|cx| {
            let mut pending = inner.pending_fallback.lock().expect("fallback");
            let Some(entry) = pending.front_mut() else { return std::task::Poll::Ready(Ok(false)); };
            if matches!(entry.history, FallbackHistory::Unstarted) {
                if crate::projection::consume_fallback_commit_fault(&inner.handle.session_path()) {
                    return std::task::Poll::Ready(Err(ProtocolError::internal("compaction fallback commit failed")));
                }
                // Native request data is independent from the retained wire suffix.
                // Capture only SessionHandle, never SessionInner or this entry.
                let bytes = entry.text.len().saturating_add(root_buffer_slot());
                let owner = match root_buffer_owner(inner, bytes) {
                    Ok(owner) => owner,
                    Err(error) => return std::task::Poll::Ready(Err(error)),
                };
                let text = root_buffer(entry.text.value.clone(), owner, bytes);
                let handle = Arc::clone(&inner.handle);
                entry.history = FallbackHistory::InFlight(Box::pin(async move {
                    let PaidBuffer { value, _owner } = text;
                    let result = handle.push_item(protocol::ConversationItem::assistant(value, vec![])).await
                        .map_err(|_| ProtocolError::internal("compaction fallback commit failed"));
                    drop(_owner);
                    result
                }));
            }
            if let FallbackHistory::InFlight(future) = &mut entry.history {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(result) => entry.history = FallbackHistory::Complete(result),
                }
            }
            let FallbackHistory::Complete(result) = &entry.history else { unreachable!() };
            std::task::Poll::Ready(result.clone().map(|()| true))
        }).await?;
        if !available { return Ok(()); }
        let mut pending = inner.pending_fallback.lock().expect("fallback");
        let Some(entry) = pending.front() else { continue; };
        // SDK chunk and encoded notification are simultaneous independent copies.
        let bytes = entry.text.len().saturating_mul(8).saturating_add(root_buffer_slot());
        let _wire_owner = root_buffer_owner(inner, bytes)?;
        inner.skip_agent_journal.store(true, Ordering::SeqCst);
        let ticket = if inner.protocol_v2.load(Ordering::SeqCst) {
            let chunk = v2::ContentChunk::new(
                v2::ContentBlock::Text(v2::TextContent::new(entry.text.value.clone())), entry.id.clone());
            emit_v2(inner, &inner.handle.session_id(), v2::SessionUpdate::AgentMessageChunk(chunk))
        } else {
            let chunk = v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(entry.text.value.clone())))
                .message_id(v1::MessageId::new(entry.id.clone()));
            SessionCell { inner: Arc::clone(inner) }.emit(
                &v1::SessionId::new(inner.handle.session_id()), v1::SessionUpdate::AgentMessageChunk(chunk))
        }?;
        if let Some(ticket) = ticket { tickets.push(ticket); }
        // No await separates successful admission from transferring its receipt.
        pending.pop_front();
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

fn confirm_child_write(event: SessionEvent, emitted: bool) {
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
