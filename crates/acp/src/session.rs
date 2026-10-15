//! One live ACP session. The history lease stays inside the chat actor.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::{v1, v2};
use agent_client_protocol::RequestCancellation;
use async_trait::async_trait;
use chat::{ClientContentStore, PromptInsertError};
use protocol::ClientMessageMeta;
use shell::{
    ClientSubmission, SessionCommand, SessionEvent, SessionEventReceiver, SessionHandle, StopCause,
    TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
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
    pub turns: Arc<TurnSlots>,
    pub connection: ConnectionId,
    pub response_gate: Arc<tokio::sync::Mutex<()>>,
    pub close_connection: Arc<dyn Fn() + Send + Sync>,
}

struct SessionInner {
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

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.inner.busy.store(false, Ordering::SeqCst);
        self.inner.links.turns.release();
    }
}

impl SessionCell {
    pub(crate) fn new(
        handle: Arc<SessionHandle>,
        cancel: CancellationToken,
        links: SessionLinks,
    ) -> Self {
        let owner = ResourceOwner::new(links.connection, handle.session_id());
        Self {
            inner: Arc::new(SessionInner {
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
                pump: Mutex::new(None),
                messages: AtomicU64::new(0),
                v2_foreground: Mutex::new(V2Foreground::default()),
            }),
        }
    }

    /// Claim this session and one foreground slot. A second caller is rejected
    /// without waiting for [`Self::prompt_lock`].
    pub(crate) fn try_begin(&self) -> AcpResult<TurnGuard> {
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

    /// Run one standard v1 prompt. Holds [`TurnLease`] until the notifications
    /// are flushed, the final response is written, and `ReleaseTurn` runs.
    pub(crate) async fn prompt_v1(
        &self,
        request: v1::PromptRequest,
        rpc: RpcToken,
    ) -> AcpResult<()> {
        // `cancel_current` must not take this lock.
        let _prompt = self.inner.prompt_lock.lock().await;
        let generation = self.inner.active_generation.load(Ordering::SeqCst);
        let prompt_id = format!("p-{generation}");
        let turn_cancel = self.inner.turn_cancel.lock().expect("turn cancel").clone();
        let text = prompt_body(&request.prompt, &self.inner.links.limits)?;
        let blocks = request
            .prompt
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| ProtocolError::invalid_params(error.to_string()))?;
        if turn_cancel.is_cancelled() {
            return self
                .finish(
                    rpc,
                    Ok(v1::PromptResponse::new(v1::StopReason::Cancelled)),
                    None,
                    Vec::new(),
                    None,
                )
                .await;
        }
        let store = ClientContentStore::open(self.inner.handle.session_path().as_path())
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let staged = store
            .stage(blocks)
            .await
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let prepared = store
            .publish_ready(staged)
            .await
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let content_ref = prepared.content_ref().clone();
        let submission = ClientSubmission::new(
            prepared,
            ClientMessageMeta {
                message_id: prompt_id.clone(),
                content_ref,
                history_epoch: 0,
            },
        );
        let session_id = request.session_id.clone();
        let (accepted_rx, outcome_rx) = self
            .inner
            .handle
            .prompt_client(prompt_id.clone(), text, submission)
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
        let mut events = EventHold::take(&self.inner)?;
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
        request: v2::PromptRequest,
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
        let text = prompt_body_v2(&request.prompt, &self.inner.links.limits)?;
        let blocks = request
            .prompt
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| ProtocolError::invalid_params(error.to_string()))?;
        let store = ClientContentStore::open(self.inner.handle.session_path().as_path())
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let staged = store
            .stage(blocks)
            .await
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let prepared = store
            .publish_ready(staged)
            .await
            .map_err(|error| ProtocolError::internal(error.to_string()))?;
        let content_ref = prepared.content_ref().clone();
        let submission = ClientSubmission::new(
            prepared,
            ClientMessageMeta {
                message_id: message_id.clone(),
                content_ref,
                history_epoch: 0,
            },
        );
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
            .prompt_client(message_id.clone(), text, submission)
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
                            return;
                        }
                    },
                }
            };
            ready.ready.store(true, Ordering::SeqCst);
            ready.ready_notify.notify_waiters();
            let mut translator = V2Events::default();
            translator.set_cwd(inner.handle.cwd());
            let mut tickets = Vec::new();
            let mut reads = 0usize;
            let mut after_idle = false;
            let session_id = inner.handle.session_id();
            loop {
                let Some(event) = rx.recv().await else {
                    break;
                };
                if matches!(event, SessionEvent::PromptStarted { .. }) {
                    after_idle = false;
                }
                reads = reads.saturating_add(1);
                let ended = matches!(event, SessionEvent::TurnEnded { .. });
                let prompt_id = match &event {
                    SessionEvent::TurnEnded { prompt_id, .. } => Some(prompt_id.clone()),
                    _ => None,
                };
                let mut idle_required = false;
                let mut idle_sent = false;
                match translator.translate(&event) {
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
                                Err(_) => {}
                            }
                        }
                    }
                    Err(_) if ended => idle_required = true,
                    Err(_) => {}
                }
                if ended {
                    let terminal_ok = !idle_required || idle_sent;
                    if terminal_ok {
                        if let Some(prompt_id) = prompt_id {
                            let (ack_tx, ack_rx) = oneshot::channel();
                            let done = TurnDone::Finished(TurnTickets {
                                tickets: std::mem::take(&mut tickets),
                                ack: ack_tx,
                            });
                            if let Some(waiter) = take_waiter(&inner, &prompt_id) {
                                if waiter.send(done).is_ok() {
                                    let _ = ack_rx.await;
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
            *inner.events.lock().expect("events") = Some(rx);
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
                        let mut usage = self.inner.usage.lock().expect("usage");
                        usage.translate(&event)
                    } {
                        Ok(updates) => updates,
                        Err(error) => {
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
    slot: &'a Mutex<Option<SessionEventReceiver>>,
    rx: Option<SessionEventReceiver>,
    reads: usize,
}

impl<'a> EventHold<'a> {
    fn take(inner: &'a SessionInner) -> AcpResult<Self> {
        let existing = {
            let mut slot = inner.events.lock().expect("events");
            slot.take()
        };
        let rx = match existing {
            Some(rx) => rx,
            None => inner
                .handle
                .subscribe()
                .map_err(|_| ProtocolError::internal("session events are already subscribed"))?,
        };
        Ok(Self {
            slot: &inner.events,
            rx: Some(rx),
            reads: 0,
        })
    }

    fn finish_all(&mut self) {
        if let Some(rx) = self.rx.as_mut() {
            for _ in 0..self.reads {
                rx.finish_write();
            }
        }
        self.reads = 0;
    }
}

impl Drop for EventHold<'_> {
    fn drop(&mut self) {
        self.finish_all();
        if let Some(rx) = self.rx.take() {
            *self.slot.lock().expect("events") = Some(rx);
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
    let params =
        serde_json::to_value(&note).map_err(|error| ProtocolError::internal(error.to_string()))?;
    (inner.links.notify)("session/update", params)
}

fn prompt_body_v2(blocks: &[v2::ContentBlock], limits: &ServerLimits) -> AcpResult<String> {
    if blocks.is_empty() || blocks.len() > limits.max_blocks {
        return Err(ProtocolError::invalid_params(
            "prompt block count is invalid",
        ));
    }
    let mut text = String::new();
    for block in blocks {
        match block {
            v2::ContentBlock::Text(item) => {
                text.push_str(&item.text);
                text.push('\n');
            }
            v2::ContentBlock::ResourceLink(link) => {
                text.push_str(&link.name);
                text.push(' ');
                text.push_str(&link.uri);
                text.push('\n');
            }
            v2::ContentBlock::Image(_)
            | v2::ContentBlock::Audio(_)
            | v2::ContentBlock::Resource(_) => {
                return Err(ProtocolError::invalid_params(
                    "content block is not supported by this model",
                ));
            }
            _ => {
                return Err(ProtocolError::invalid_params(
                    "content block is not supported by this model",
                ));
            }
        }
    }
    if text.len() > limits.text_bytes {
        return Err(ProtocolError::invalid_params("prompt text is too large"));
    }
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Err(ProtocolError::invalid_params("prompt text is empty"));
    }
    Ok(trimmed)
}

fn prompt_body(blocks: &[v1::ContentBlock], limits: &ServerLimits) -> AcpResult<String> {
    if blocks.is_empty() || blocks.len() > limits.max_blocks {
        return Err(ProtocolError::invalid_params(
            "prompt block count is invalid",
        ));
    }
    let mut text = String::new();
    for block in blocks {
        match block {
            v1::ContentBlock::Text(item) => {
                text.push_str(&item.text);
                text.push('\n');
            }
            v1::ContentBlock::ResourceLink(link) => {
                text.push_str(&link.name);
                text.push(' ');
                text.push_str(&link.uri);
                text.push('\n');
            }
            v1::ContentBlock::Image(_)
            | v1::ContentBlock::Audio(_)
            | v1::ContentBlock::Resource(_) => {
                return Err(ProtocolError::invalid_params(
                    "content block is not supported by this model",
                ));
            }
            _ => {
                return Err(ProtocolError::invalid_params(
                    "content block is not supported by this model",
                ));
            }
        }
    }
    if text.len() > limits.text_bytes {
        return Err(ProtocolError::invalid_params("prompt text is too large"));
    }
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Err(ProtocolError::invalid_params("prompt text is empty"));
    }
    Ok(trimmed)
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
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.inner.cancel.cancel();
        self.inner.turn_cancel.lock().expect("turn cancel").cancel();
        let id = ResourceId::raw_zero();
        self.inner
            .handle
            .shutdown()
            .await
            .map_err(|message| ResourceCleanupError::new(id, message))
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
