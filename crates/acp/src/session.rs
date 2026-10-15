//! One live ACP session. The history lease stays inside the chat actor.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::v1;
use async_trait::async_trait;
use chat::ClientContentStore;
use protocol::ClientMessageMeta;
use shell::{
    ClientSubmission, SessionCommand, SessionEvent, SessionEventReceiver, SessionHandle, StopCause,
    TurnOutcome,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::error::{AcpResult, ProtocolError};
use crate::events::V1Events;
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
#[derive(Default)]
pub(crate) struct SessionPermit {
    id: Mutex<String>,
}

impl SessionPermit {
    pub(crate) fn bind(&self, id: String) {
        *self.id.lock().expect("session permit") = id;
    }

    pub(crate) fn id(&self) -> String {
        self.id.lock().expect("session permit").clone()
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
    usage: Mutex<V1Events>,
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
                usage: Mutex::new(V1Events::default()),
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
