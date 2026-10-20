//! One live ACP session. The history lease stays inside the chat actor.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::{v1, v2};
use agent_client_protocol::RequestCancellation;
use async_trait::async_trait;
use chat::{ClientContentStore, PromptInsertError};
use crate::content::{ContentNormalizer, InputCapabilities, WireContent};
use shell::{
    SessionCommand, SessionEvent, SessionEventReceiver, SessionHandle, StopCause,
    TurnOutcome,
};
use tokio::sync::{oneshot, mpsc, Notify};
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
    id: Arc<Mutex<String>>,
}

impl Default for SessionPermit {
    fn default() -> Self {
        Self {
            id: Arc::new(Mutex::new(String::new())),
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
}

struct SessionInner {
    consumer_failure:Mutex<Option<ProtocolError>>,
    consumer_transport_pending:AtomicBool,
    failed_consumer:tokio::sync::Mutex<Option<(SessionEventReceiver,Vec<WriteTicket>)>>,
    live_ready:AtomicBool,
    live_notify:Notify,
    v1_active:Mutex<Option<mpsc::UnboundedSender<SessionEvent>>>,
    v1_pump_tx:Mutex<Option<mpsc::UnboundedSender<V1PumpCommand>>>,
    history_displays: Mutex<(Option<String>,Option<String>)>,
    history_before_assistant:AtomicU64,
    history_turn: Mutex<String>,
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
    config_delivered: Mutex<(u64,Vec<WriteTicket>)>,
    failed_config_tickets:Mutex<Vec<WriteTicket>>,
    pump: Mutex<Option<Arc<EventPump>>>,
    messages: AtomicU64,
    /// One foreground slot for the running turn and every prompt queued behind it.
    v2_foreground: Mutex<V2Foreground>,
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
    ack: oneshot::Sender<()>,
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
    fn drop(&mut self) { self.0.config_inflight.fetch_sub(1, Ordering::SeqCst); }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.inner.busy.store(false, Ordering::SeqCst);
        self.inner.links.turns.release();
    }
}

impl SessionCell {
    pub(crate) fn owns_handle(&self, handle:&Arc<SessionHandle>)->bool { Arc::ptr_eq(&self.inner.handle,handle) }
    pub fn consumer_failure(&self)->Option<ProtocolError>{self.inner.consumer_failure.lock().expect("consumer failure").clone()}
    pub(crate) fn finish_consumer_connection_cleanup(&self){if self.inner.consumer_transport_pending.swap(false,Ordering::SeqCst){(self.inner.links.close_connection)();}}
    pub(crate) fn consumer_connection_cleanup_pending(&self)->bool{self.inner.consumer_transport_pending.load(Ordering::SeqCst)}
    pub fn consumer_shutdown_requested(&self)->bool{self.inner.pump_stop.is_cancelled()}
    pub(crate) fn activate_live(&self){self.inner.live_ready.store(true,Ordering::SeqCst);self.inner.live_notify.notify_waiters();}
    pub(crate) async fn initialize_consumer(&self,flavor:crate::ProtocolFlavor)->AcpResult<()>{if flavor==crate::ProtocolFlavor::V1{self.ensure_v1_pump().await}else{self.ensure_pump().await;Ok(())}}
    pub(crate) fn bind_lifecycle_gate(&self, gate: Arc<tokio::sync::Mutex<()>>) {
        *self.inner.lifecycle_gate.lock().expect("lifecycle gate") = Some(gate);
    }

    pub(crate) fn set_history_epoch(&self, epoch:u64) {self.inner.history_epoch.store(epoch,Ordering::SeqCst);}

    pub(crate) async fn initialize_history(&self) -> AcpResult<()> {
        self.set_history_epoch(self.inner.handle.history_epoch().await.map_err(ProtocolError::internal)?);
        let sequence=self.inner.handle.client_message_sequence().await.map_err(ProtocolError::internal)?;
        self.inner.generation.store(sequence,Ordering::SeqCst);
        self.inner.messages.store(sequence,Ordering::SeqCst);
        Ok(())
    }

    fn enter_mutation(&self) -> AcpResult<Option<tokio::sync::OwnedMutexGuard<()>>> {
        self.inner.lifecycle_gate.lock().expect("lifecycle gate").clone().map(|gate| gate.try_lock_owned().map_err(|_|ProtocolError::invalid_request("session lifecycle operation in progress"))).transpose()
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
            || self.inner.v2_foreground.lock().expect("foreground").inflight > 0
    }

    pub async fn close(&self) -> AcpResult<crate::CleanupReport> {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        self.inner.turn_cancel.lock().expect("turn cancel").cancel();
        self.inner.handle.shutdown_subagents().await.map_err(|error|ProtocolError::internal(error.to_string()))?;
        self.inner.handle.shutdown().await.map_err(ProtocolError::internal)?;
        self.inner.pump_stop.cancel();
        if self.inner.pump.lock().expect("event pump").is_some() {
            loop {
                let done=self.inner.pump_done.notified();
                if self.inner.pump_finished.load(Ordering::SeqCst) { break; }
                done.await;
            }
        }
        // An errored write barrier is not a receipt. Preserve the receiver and
        // its source guards on failure; a later close can confirm and retry.
        {
            let mut failed=self.inner.failed_consumer.lock().await;
            if let Some((_,tickets))=failed.as_ref(){
                self.inner.links.outbox.barrier(tickets).await.map_err(|_|ProtocolError::internal("event consumer write shutdown not confirmed; retry close"))?;
                failed.take();
            }
        }
        self.inner.handle.shutdown_history().await.map_err(ProtocolError::internal)?;
        Ok(crate::CleanupReport { confirmed: 1, ..Default::default() })
    }

    pub(crate) async fn replay(&self, flavor: crate::ProtocolFlavor) -> AcpResult<crate::ReplayTicket> {
        if self.is_busy() { return Err(ProtocolError::invalid_request("session has an active prompt")); }
        let (snapshot_guard,projection_cap)=crate::history::HistoryProjector::reserve_snapshot(&self.inner.handle,&self.inner.links.content_budget).await?;
        let (updates,mut content)=crate::history::HistoryProjector::project(&self.inner.handle, flavor,&self.inner.links.content_budget,projection_cap).await?;
        content.push(snapshot_guard);
        let update_count=updates.len();
        let mut replay=crate::ReplayTicket{update_count,outbox:self.inner.links.outbox.clone(),tickets:Vec::new(),content:Some(content)};
        for update in updates {
            match (self.inner.links.notify)("session/update", serde_json::json!({"sessionId":self.inner.handle.session_id(),"update":update})) {
                Ok(ticket)=>replay.tickets.push(ticket),
                Err(error)=>return Err(error),
            }
            if replay.tickets.len() >= 16 {
                self.inner.links.outbox.barrier(&replay.tickets).await?;
                replay.tickets.clear();
            }
        }
        Ok(replay)
    }

    pub(crate) async fn config_view(&self) -> AcpResult<crate::ConfigView> {
        let snapshot = self.inner.handle.config_snapshot().await.map_err(ProtocolError::internal)?;
        Ok(crate::ConfigView::from_runtime(&snapshot, crate::ConfigCapabilities::default()))
    }

    pub(crate) async fn set_legacy_model(&self, model_id: &str, cancellation: RequestCancellation) -> AcpResult<crate::ConfigView> {
        let shell::SessionConfigChange::Route { provider, model } = crate::legacy_model_change(model_id)? else { unreachable!() };
        let value = serde_json::to_string(&(provider, model)).map_err(|_| ProtocolError::internal("legacy model encoding failed"))?;
        self.set_config("model", &value, cancellation, crate::ProtocolFlavor::V1).await
    }

    pub(crate) async fn set_config(&self, id: &str, value: &str, cancellation: RequestCancellation, flavor: crate::ProtocolFlavor) -> AcpResult<crate::ConfigView> {
        let mutation = self.enter_mutation()?;
        self.inner.config_inflight.fetch_add(1, Ordering::SeqCst);
        let _admission = ConfigAdmission(Arc::clone(&self.inner));
        drop(mutation);
        if self.inner.closed.load(Ordering::SeqCst) { return Err(ProtocolError::invalid_request("session is closed")); }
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
                let snapshot = self.inner.handle.config_snapshot().await.map_err(ProtocolError::internal)?;
                (snapshot, Some(error))
            }
            Err(error) => return Err(ProtocolError::invalid_params(error)),
        };
        if snapshot.active_turn.is_none() {
            let tickets = match emit_config_once(&self.inner, &snapshot, flavor) {
                Ok(tickets) => tickets,
                Err(error) => {
                    consumer_fault(&self.inner,error.clone());let partial=std::mem::take(&mut *self.inner.failed_config_tickets.lock().expect("failed config tickets"));
                    if let Err(flush_error)=self.inner.links.outbox.barrier(&partial).await{consumer_fault(&self.inner,flush_error);}
                    (self.inner.links.close_connection)();return Err(error);
                }
            };
            if let Err(error) = self.inner.links.outbox.barrier(&tickets).await {
                self.inner.cancel.cancel();
                (self.inner.links.close_connection)();
                return Err(error);
            }
        }
        if let Some(error) = committed_error { return Err(ProtocolError::internal(error)); }
        Ok(crate::ConfigView::from_runtime(&snapshot, crate::ConfigCapabilities::default()))
    }

    pub(crate) fn new(
        handle: Arc<SessionHandle>,
        cancel: CancellationToken,
        links: SessionLinks,
    ) -> Self {
        let owner = ResourceOwner::new(links.connection, handle.session_id());
        Self {
            inner: Arc::new(SessionInner {
                consumer_failure:Mutex::new(None),
                consumer_transport_pending:AtomicBool::new(false),
                failed_consumer:tokio::sync::Mutex::new(None),
                live_ready:AtomicBool::new(false),live_notify:Notify::new(),v1_active:Mutex::new(None),v1_pump_tx:Mutex::new(None),
                history_displays: Mutex::new((None,None)),
                history_before_assistant:AtomicU64::new(0),
                history_turn: Mutex::new(String::new()),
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
                usage: Mutex::new(V1Events::default()),
                config_delivered: Mutex::new((0,Vec::new())),
                failed_config_tickets:Mutex::new(Vec::new()),
                pump: Mutex::new(None),
                messages: AtomicU64::new(0),
                v2_foreground: Mutex::new(V2Foreground::default()),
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

    pub(crate) fn fail_reply(&self, rpc: RpcToken, error: ProtocolError) {
        if let Some(reply) = self
            .inner
            .replies
            .lock()
            .expect("replies")
            .remove(&rpc.raw())
        {
            let _ = (reply.send)(Err(error));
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
        ContentNormalizer::new(self.inner.links.limits, Arc::clone(&self.inner.links.content_budget), self.inner.handle.image_store(), message_id)
    }
    fn input_capabilities(&self) -> InputCapabilities {
        let slot = self.inner.handle.live_route_slot();
        let route = slot.as_ref().map(|slot| slot.lock().expect("live route").clone());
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
        let turn_cancel = self.inner.turn_cancel.lock().expect("turn cancel").clone();
        let store = ClientContentStore::open(self.inner.handle.session_path().as_path())
            .map_err(|_| ProtocolError::internal("client content store unavailable"))?;
        let prepared = self.normalizer(prompt_id.clone()).prepare(
            request.prompt.into_iter().map(WireContent::Unknown).collect(),
            &self.input_capabilities(), &store, turn_cancel.clone(),
        ).await;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) if error.code == ProtocolError::REQUEST_CANCELLED => {
                return self.finish(rpc, Ok(v1::PromptResponse::new(v1::StopReason::Cancelled)), None, Vec::new(), None).await;
            }
            Err(error) => return Err(error),
        };
        let session_id = request.session_id.clone();
        let mut events = EventHold::take(&self.inner)?;
        let (accepted_rx, outcome_rx) = self
            .inner
            .handle
            .prompt_client_with_images(prompt_id.clone(), prepared.text, prepared.images, prepared.client_submission)
            .map_err(ProtocolError::internal)?;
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
        match accepted_rx.await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return self
                    .finish(
                        rpc,
                        Err(ProtocolError::internal(error.to_string())),
                        Some(&mut events),
                        Vec::new(),
                        Some(lease),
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
                        Some(lease),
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
            lease,
        )
        .await
    }

    /// Accept a v2 prompt as soon as the user message is inserted. The receipt
    /// is the live message id. Idle, not this response, ends the turn.
    pub(crate) async fn prompt_v2(
        &self,
        request: crate::content::RawV2PromptRequest,
        rpc: RpcToken,
    ) -> AcpResult<()> {
        // Queued prompts share the session's one slot. A new slot is taken only
        // when this prompt is the one that will run.
        let share = self.share_foreground()?;
        if self.v2_cancelled(rpc) {
            self.reply_v2(rpc, Err(cancelled_error()))?;
            drop(share);
            return Ok(());
        }
        self.ensure_pump().await;
        if self.v2_cancelled(rpc) {
            self.reply_v2(rpc, Err(cancelled_error()))?;
            drop(share);
            return Ok(());
        }
        let generation = self.inner.messages.fetch_add(1, Ordering::Relaxed) + 1;
        let message_id = format!("u{generation}");
        let store = ClientContentStore::open(self.inner.handle.session_path().as_path())
            .map_err(|_| ProtocolError::internal("client content store unavailable"))?;
        let prepare_cancel = self.inner.cancel.child_token();
        let normalizer = self.normalizer(message_id.clone());
        let capabilities = self.input_capabilities();
        let preparation = normalizer.prepare(
            request.prompt.into_iter().map(WireContent::Unknown).collect(),
            &capabilities, &store, prepare_cancel.clone(),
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
        let (accepted_rx, _outcome_rx) = self
            .inner
            .handle
            .prompt_client_with_images(message_id.clone(), prepared.text, prepared.images, prepared.client_submission)
            .map_err(ProtocolError::internal)?;
        let release_id = message_id.clone();
        let handle = Arc::clone(&self.inner.handle);
        let mut lease = TurnLease::hold(
            self.inner.owner.clone(),
            message_id.clone(),
            generation,
            move || {
                handle.send(SessionCommand::ReleaseTurn {
                    prompt_id: release_id,
                });
            },
        );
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
                drop(lease);
                drop(share);
                return Ok(());
            }
            Ok(Err(PromptInsertError::CommitUnknown)) => {
                self.forget_waiter(&message_id);
                self.abandon_v2(rpc);
                (self.inner.links.close_connection)();
                drop(lease);
                drop(share);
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
                drop(lease);
                drop(share);
                return Ok(());
            }
        }
        let tickets = match done_rx.await {
            Ok(TurnDone::Finished(done)) => {
                let barrier = self.inner.links.outbox.barrier(&done.tickets).await;
                let _ = done.ack.send(());
                if let Err(error) = barrier {
                    lease.disarm();
                    share.hold_unfinished();
                    return Err(error);
                }
            }
            Ok(TurnDone::TerminalUnsent) => {
                // Idle never reached the client. Keep the session slot and do
                // not ReleaseTurn, or the shell starts the next queued prompt.
                lease.disarm();
                share.hold_unfinished();
                return Ok(());
            }
            Err(_) => {
                drop(lease);
                drop(share);
                return Ok(());
            }
        };
        let _ = tickets;
        drop(lease);
        drop(share);
        Ok(())
    }

    /// Hold one connection foreground slot for this session's running turn and
    /// its queue. A prompt that only waits does not take another slot.
    fn share_foreground(&self) -> AcpResult<ForegroundShare> {
        let _mutation = self.enter_mutation()?;
        if self.inner.closed.load(Ordering::SeqCst) { return Err(ProtocolError::invalid_request("session is closed")); }
        let mut gate = self.inner.v2_foreground.lock().expect("v2 foreground");
        if gate.slot.is_none() {
            if !self.inner.links.turns.try_acquire() {
                return Err(ProtocolError::invalid_request("foreground turn limit"));
            }
            gate.slot = Some(SlotGuard {
                turns: Arc::clone(&self.inner.links.turns),
            });
        }
        gate.inflight = gate.inflight.saturating_add(1);
        Ok(ForegroundShare {
            inner: Arc::clone(&self.inner),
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
        });
        *slot = Some(Arc::clone(&pump));
        (pump, true)
    }

    async fn ensure_v1_pump(&self)->AcpResult<()>{
        let(pump,created)=self.start_pump();if !created{return Ok(());}
        let mut rx=match self.inner.handle.subscribe(){Ok(rx)=>rx,Err(_)=>{self.inner.pump_finished.store(true,Ordering::SeqCst);return Err(ProtocolError::internal("session event receiver unavailable"));}};
        let(tx,mut commands)=mpsc::unbounded_channel();*self.inner.v1_pump_tx.lock().expect("v1 pump")=Some(tx);
        let inner=self.inner.clone();pump.ready.store(true,Ordering::SeqCst);pump.ready_notify.notify_waiters();
        tokio::spawn(async move{
            let cell=SessionCell{inner:inner.clone()};let mut returned=std::collections::VecDeque::new();let mut stream_closed=false;let mut unconfirmed=None;
            loop{let ready=inner.live_notify.notified();if inner.live_ready.load(Ordering::SeqCst){break;}tokio::select!{_ = ready=>{},_ = inner.pump_stop.cancelled()=>{drop(rx);inner.pump_finished.store(true,Ordering::SeqCst);inner.pump_done.notify_waiters();return;}}}
            loop{
                if inner.pump_stop.is_cancelled()&&inner.v1_active.lock().expect("v1 active").is_none()&&returned.is_empty(){break;}
                let event=if let Some(event)=returned.pop_front(){Some(event)}else{tokio::select!{biased;
                    command=commands.recv()=>{match command{Some(V1PumpCommand::Finished(count))=>{for _ in 0..count{rx.finish_write();}},Some(V1PumpCommand::Returned(events))=>returned.extend(events),None=>break,}continue;},
                    _=inner.pump_stop.cancelled(),if inner.v1_active.lock().expect("v1 active").is_none()=>break,
                    event=rx.recv(),if !stream_closed=>{if event.is_none(){stream_closed=true;inner.v1_active.lock().expect("v1 active").take();}event},
                }};
                let Some(mut event)=event else{continue;};
                if let SessionEvent::ForkBarrier{done}=&event {if let Some(done)=done.lock().expect("fork barrier").take(){let _=done.send(());}rx.finish_write();continue;}
                let active=inner.v1_active.lock().expect("v1 active").clone();
                if let Some(active)=active{match active.send(event){Ok(())=>continue,Err(error)=>event=error.0}}
                if let SessionEvent::DisplayStarted{source,..}=&event{inner.history_epoch.store(source.history_epoch,Ordering::SeqCst);}
                if let SessionEvent::DisplayStarted{id,kind,..}=&event{let mut displays=inner.history_displays.lock().expect("history displays");match kind{protocol::DisplayKind::Assistant=>displays.0=Some(id.clone()),protocol::DisplayKind::Thought=>displays.1=Some(id.clone()),_=>{}}}
                if let SessionEvent::HistoryPosition{before_assistant_ordinal}=&event{inner.history_before_assistant.store(*before_assistant_ordinal,Ordering::SeqCst);}
                if let SessionEvent::PromptStarted{prompt_id,..}=&event{inner.history_before_assistant.store(0,Ordering::SeqCst);*inner.history_turn.lock().expect("history turn")=prompt_id.clone();}
                let mut tickets=Vec::new();
                let translated=if let SessionEvent::ConfigCommitted{config}=&event{emit_config_once(&inner,config,crate::ProtocolFlavor::V1).map(|writes|{tickets.extend(writes);Vec::new()})}else{inner.usage.lock().expect("usage").translate(&event)};
                let mut failure=None;
                match translated{
                    Ok(updates)=>{for update in updates{match cell.emit(&v1::SessionId::new(inner.handle.session_id()),update){Ok(ticket)=>tickets.push(ticket),Err(error)=>{failure=Some(error);break;}}}},
                    Err(error)=>{tickets.extend(std::mem::take(&mut *inner.failed_config_tickets.lock().expect("failed config tickets")));failure=Some(error);}
                }
                if let Some(error)=failure.as_ref(){consumer_fault(&inner,error.clone());}
                if let Err(error)=inner.links.outbox.barrier(&tickets).await{consumer_fault(&inner,error.clone());failure=Some(error);unconfirmed=Some(tickets);}
                if unconfirmed.is_none(){rx.finish_write();}
                if failure.is_some(){
                    // Keep the physical writer available for the unconfirmed
                    // tickets; stopping it would destroy the only flush path.
                    if unconfirmed.is_none(){(inner.links.close_connection)();}
                    break;
                }
            }
            inner.v1_active.lock().expect("v1 active").take();inner.v1_pump_tx.lock().expect("v1 pump").take();if let Some(tickets)=unconfirmed{inner.consumer_transport_pending.store(true,Ordering::SeqCst);*inner.failed_consumer.lock().await=Some((rx,tickets));}else{drop(rx);}inner.pump_finished.store(true,Ordering::SeqCst);inner.pump_done.notify_waiters();
        });Ok(())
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
                            inner.pump_finished.store(true,Ordering::SeqCst);
                            inner.pump_done.notify_waiters();
                            return;
                        }
                    },
                }
            };
            ready.ready.store(true, Ordering::SeqCst);
            ready.ready_notify.notify_waiters();
            loop{let ready=inner.live_notify.notified();if inner.live_ready.load(Ordering::SeqCst){break;}tokio::select!{_ = ready=>{},_ = inner.pump_stop.cancelled()=>{drop(rx);inner.pump_finished.store(true,Ordering::SeqCst);inner.pump_done.notify_waiters();return;}}}
            let mut translator = V2Events::default();
            translator.set_cwd(inner.handle.cwd());
            let mut tickets = Vec::new();
            let mut reads = 0usize;
            let mut after_idle = false;
            let mut projection_failed=false;
            let session_id = inner.handle.session_id();
            loop {
                let Some(event) = (tokio::select! {
                    biased;
                    _ = inner.pump_stop.cancelled() => None,
                    event = rx.recv() => event,
                }) else {
                    break;
                };
                if let SessionEvent::ForkBarrier {done}=&event {if let Some(done)=done.lock().expect("fork barrier").take(){let _=done.send(());}rx.finish_write();continue;}
                if let SessionEvent::DisplayStarted { source, .. } = &event { inner.history_epoch.store(source.history_epoch,Ordering::SeqCst); }
                if let SessionEvent::HistoryPosition{before_assistant_ordinal}=&event{inner.history_before_assistant.store(*before_assistant_ordinal,Ordering::SeqCst);}
                if let SessionEvent::PromptStarted{prompt_id,..}=&event{inner.history_before_assistant.store(0,Ordering::SeqCst);*inner.history_turn.lock().expect("history turn")=prompt_id.clone();}
                if matches!(event, SessionEvent::PromptStarted { .. }) {
                    after_idle = false;
                    projection_failed=false;
                }
                reads = reads.saturating_add(1);
                let ended = matches!(event, SessionEvent::TurnEnded { .. });
                let prompt_id = match &event {
                    SessionEvent::TurnEnded { prompt_id, .. } => Some(prompt_id.clone()),
                    _ => None,
                };
                let mut idle_required = false;
                let mut idle_sent = false;
                let translated = match &event {
                    SessionEvent::ConfigCommitted { config } => {
                        match emit_config_once(&inner, config, crate::ProtocolFlavor::V2) {
                            Ok(config_tickets) => { tickets.extend(config_tickets); Ok(Vec::new()) },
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
                                Ok(ticket) => {
                                    if idle {
                                        idle_sent = true;
                                    }
                                    tickets.push(ticket);
                                }
                                Err(_) => {projection_failed=true;}
                            }
                        }
                    }
                    Err(_) if matches!(&event, SessionEvent::ConfigCommitted { .. }) => {
                        // The committed catalog is a required control update.
                        // Losing it cannot be followed by a normal idle/release.
                        inner.cancel.cancel();
                        (inner.links.close_connection)();
                        if let Some(pump) = inner.pump.lock().expect("event pump").as_ref() {
                            for (_, waiter) in pump.waiters.lock().expect("pump waiters").drain() { let _ = waiter.send(TurnDone::TerminalUnsent); }
                        }
                        finish_reads(&mut rx, &mut reads);
                        break;
                    }
                    Err(_) if ended => idle_required = true,
                    Err(_) => {}
                }
                if ended {
                    let terminal_ok = (!idle_required || idle_sent)&&!projection_failed;
                    if terminal_ok {
                        if let Some(prompt_id) = prompt_id {
                            let (ack_tx, ack_rx) = oneshot::channel();
                            let done = TurnDone::Finished(TurnTickets {
                                tickets: std::mem::take(&mut tickets),
                                ack: ack_tx,
                            });
                            if let Some(waiter) = take_waiter(&inner, &prompt_id) {
                                if waiter.send(done).is_ok() {
                                    tokio::select! { _ = ack_rx => {}, _ = inner.pump_stop.cancelled() => {} }
                                }
                            }
                        }
                        finish_reads(&mut rx, &mut reads);
                    } else {
                        release_written(&inner, &mut rx, &mut tickets, &mut reads).await;
                        if let Some(prompt_id) = prompt_id {
                            if let Some(waiter) = take_waiter(&inner, &prompt_id) {
                                let _ = waiter.send(TurnDone::TerminalUnsent);
                            }
                        }
                    }
                    after_idle = true;
                } else if after_idle {
                    release_written(&inner, &mut rx, &mut tickets, &mut reads).await;
                }
            }
            if !tickets.is_empty() { release_written(&inner,&mut rx,&mut tickets,&mut reads).await; }
            if let Some(pump)=inner.pump.lock().expect("event pump").as_ref() {
                for (_,waiter) in pump.waiters.lock().expect("pump waiters").drain() {let _=waiter.send(TurnDone::TerminalUnsent);}
            }
            drop(rx);
            inner.pump_finished.store(true,Ordering::SeqCst);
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
        lease: TurnLease,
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
                                Some(lease),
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
                            Some(lease),
                        ).await;
                    };
                    events.reads += 1;
                    if let SessionEvent::DisplayStarted { source, .. } = &event { self.inner.history_epoch.store(source.history_epoch,Ordering::SeqCst); }
                    if let SessionEvent::DisplayStarted{id,kind,..}=&event {let mut displays=self.inner.history_displays.lock().expect("history displays");match kind {protocol::DisplayKind::Assistant=>displays.0=Some(id.clone()),protocol::DisplayKind::Thought=>displays.1=Some(id.clone()),_=>{}}}
                    if let SessionEvent::HistoryPosition{before_assistant_ordinal}=&event{self.inner.history_before_assistant.store(*before_assistant_ordinal,Ordering::SeqCst);}
                if let SessionEvent::PromptStarted{prompt_id,..}=&event{self.inner.history_before_assistant.store(0,Ordering::SeqCst);*self.inner.history_turn.lock().expect("history turn")=prompt_id.clone();}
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
                            return self
                                .finish(rpc, Err(error), Some(events), tickets, Some(lease))
                                .await;
                        }
                    };
                    for update in updates {
                        match self.emit(session_id, update) {
                            Ok(ticket) => tickets.push(ticket),
                            Err(error) => {
                                return self
                                    .finish(
                                        rpc,
                                        Err(error),
                                        Some(events),
                                        tickets,
                                        Some(lease),
                                    )
                                    .await;
                            }
                        }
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
                    Some(lease),
                )
                .await;
        };
        let response = classify_stop(&outcome, cause.as_ref(), turn_cancel.is_cancelled())
            .map(v1::PromptResponse::new);
        self.finish(rpc, response, Some(events), tickets, Some(lease))
            .await
    }

    fn emit(
        &self,
        session_id: &v1::SessionId,
        update: v1::SessionUpdate,
    ) -> AcpResult<WriteTicket> {
        let note = v1::SessionNotification::new(session_id.clone(), update);
        let params = serde_json::to_value(&note)
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let display_id=if params["update"]["sessionUpdate"]=="plan" {Some(crate::projection::plan_identity(&self.inner.handle.session_path(),self.inner.history_epoch.load(Ordering::SeqCst))?)}else{let displays=self.inner.history_displays.lock().expect("history displays");match params["update"]["sessionUpdate"].as_str(){Some("agent_message_chunk")=>displays.0.clone(),Some("agent_thought_chunk")=>displays.1.clone(),_=>None}};
        crate::projection::append_at_position(&self.inner.handle.session_path(),self.inner.history_epoch.load(Ordering::SeqCst),crate::ProtocolFlavor::V1,&self.inner.history_turn.lock().expect("history turn"),display_id.as_deref(),&params["update"],Some(self.inner.history_before_assistant.load(Ordering::SeqCst)))?;
        (self.inner.links.notify)("session/update", params)
    }

    /// Cancel the running turn, if any. Does not wait on [`Self::prompt_lock`].
    pub async fn cancel_current(&self) -> AcpResult<()> {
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
        lease: Option<TurnLease>,
    ) -> AcpResult<()> {
        let barrier = self.inner.links.outbox.barrier(&tickets).await;
        if let Some(events) = events {
            events.finish_all();
        }
        if let Err(error) = barrier {
            self.send_reply(rpc, Err(error.clone()))?;
            drop(lease);
            return Err(error);
        }
        let _gate = self.inner.links.response_gate.lock().await;
        let wire_id = self
            .inner
            .replies
            .lock()
            .expect("replies")
            .get(&rpc.raw())
            .map(|pending| pending.wire_id.clone())
            .unwrap_or_default();
        let ticket = self.inner.links.outbox.enqueue_reply(rpc, &wire_id)?;
        self.send_reply(rpc, result)?;
        self.inner.links.outbox.written(ticket).await?;
        drop(_gate);
        drop(lease);
        Ok(())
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
}

struct EventHold<'a> {
    slot: &'a Mutex<Option<mpsc::UnboundedSender<SessionEvent>>>,
    rx: Option<mpsc::UnboundedReceiver<SessionEvent>>,
    pump:mpsc::UnboundedSender<V1PumpCommand>,
    reads: usize,
}

enum V1PumpCommand{Finished(usize),Returned(Vec<SessionEvent>)}

impl<'a> EventHold<'a> {
    fn take(inner: &'a SessionInner) -> AcpResult<Self> {
        let mut active=inner.v1_active.lock().expect("v1 active");if active.is_some(){return Err(ProtocolError::invalid_request("session event turn already active"));}
        let(tx,rx)=mpsc::unbounded_channel();*active=Some(tx);
        let pump=inner.v1_pump_tx.lock().expect("v1 pump").clone().ok_or_else(||ProtocolError::internal("session consumer unavailable"))?;
        Ok(Self {
            slot: &inner.v1_active,
            rx: Some(rx),
            pump,
            reads: 0,
        })
    }

    fn finish_all(&mut self) {
        let _=self.pump.send(V1PumpCommand::Finished(self.reads));
        self.reads = 0;
    }
}

impl Drop for EventHold<'_> {
    fn drop(&mut self) {
        self.finish_all();
        self.slot.lock().expect("v1 active").take();
        if let Some(mut rx)=self.rx.take(){let mut events=Vec::new();while let Ok(event)=rx.try_recv(){events.push(event);}let _=self.pump.send(V1PumpCommand::Returned(events));}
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

struct ForegroundShare {
    inner: Arc<SessionInner>,
}

impl ForegroundShare {
    /// Idle was not delivered. Keep this session's foreground slot.
    fn hold_unfinished(self) {
        std::mem::forget(self);
    }
}

impl Drop for ForegroundShare {
    fn drop(&mut self) {
        let mut gate = self.inner.v2_foreground.lock().expect("v2 foreground");
        gate.inflight = gate.inflight.saturating_sub(1);
        if gate.inflight == 0 {
            gate.slot.take();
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

fn finish_reads(rx: &mut SessionEventReceiver, reads: &mut usize) {
    for _ in 0..*reads {
        rx.finish_write();
    }
    *reads = 0;
}

async fn release_written(
    inner: &SessionInner,
    rx: &mut SessionEventReceiver,
    tickets: &mut Vec<WriteTicket>,
    reads: &mut usize,
) {
    let pending = std::mem::take(tickets);
    let _ = inner.links.outbox.barrier(&pending).await;
    finish_reads(rx, reads);
}

fn emit_v2(
    inner: &SessionInner,
    session_id: &str,
    update: v2::SessionUpdate,
) -> AcpResult<WriteTicket> {
    let note = v2::UpdateSessionNotification::new(session_id, update);
    let mut params =
        serde_json::to_value(&note).map_err(|error| ProtocolError::internal(error.to_string()))?;
    if params["update"]["sessionUpdate"]=="plan_update" {params["update"]["plan"]["planId"]=serde_json::json!(crate::projection::plan_identity(&inner.handle.session_path(),inner.history_epoch.load(Ordering::SeqCst))?);}
    crate::projection::append_at_position(&inner.handle.session_path(),inner.history_epoch.load(Ordering::SeqCst),crate::ProtocolFlavor::V2,&inner.history_turn.lock().expect("history turn"),params["update"]["messageId"].as_str(),&params["update"],Some(inner.history_before_assistant.load(Ordering::SeqCst)))?;
    (inner.links.notify)("session/update", params)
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
    if matches!(cause, Some(StopCause::Error)) {
        return Err(ProtocolError::internal("turn failed"));
    }
    Ok(v1::StopReason::EndTurn)
}

#[async_trait]
impl OwnedResource for SessionCell {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        self.close().await.map(|_| ()).map_err(|error| ResourceCleanupError::new(ResourceId::raw_zero(), error.message))
    }
}

async fn recv_event(events: &mut EventHold<'_>) -> Option<SessionEvent> {
    match events.rx.as_mut() {
        Some(rx) => rx.recv().await,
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
fn consumer_fault(inner:&SessionInner,error:ProtocolError){
    let mut failure=inner.consumer_failure.lock().expect("consumer failure");if failure.is_none(){*failure=Some(error);}drop(failure);
    inner.closed.store(true,Ordering::SeqCst);inner.cancel.cancel();inner.turn_cancel.lock().expect("turn cancel").cancel();inner.handle.send(SessionCommand::Shutdown);
}

fn emit_config_once(inner: &SessionInner, config: &shell::CommittedConfig, flavor: crate::ProtocolFlavor) -> AcpResult<Vec<WriteTicket>> {
    let mut delivered = inner.config_delivered.lock().expect("config revisions");
    if config.revision <= delivered.0 { return Ok(delivered.1.clone()); }
    let view = crate::ConfigView::from_runtime(config, crate::ConfigCapabilities::default());
    let session_id = inner.handle.session_id();
    if crate::config::take_config_notification_fault(&session_id) { return Err(ProtocolError::internal("injected config notification rejection")); }
    let mut tickets = Vec::new();
    match flavor {
        crate::ProtocolFlavor::V1 => {
            for update in [v1::SessionUpdate::ConfigOptionUpdate(v1::ConfigOptionUpdate::new(view.v1_options)), v1::SessionUpdate::CurrentModeUpdate(v1::CurrentModeUpdate::new(view.modes.current_mode_id))] {
                let note = v1::SessionNotification::new(session_id.clone(), update);
                let params = serde_json::to_value(note).map_err(|_| ProtocolError::internal("configuration encoding failed"))?;
                match (inner.links.notify)("session/update", params){Ok(ticket)=>tickets.push(ticket),Err(error)=>{inner.failed_config_tickets.lock().expect("failed config tickets").extend(tickets);return Err(error);}}
            }
        }
        crate::ProtocolFlavor::V2 => tickets.push(emit_v2(inner, &session_id, v2::SessionUpdate::ConfigOptionUpdate(v2::ConfigOptionUpdate::new(view.v2_options)))?),
    }
    *delivered = (config.revision,tickets.clone());
    Ok(tickets)
}
