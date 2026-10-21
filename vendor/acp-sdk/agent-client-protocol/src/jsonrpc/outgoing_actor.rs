// Types re-exported from crate root
use futures::StreamExt as _;
use futures::channel::mpsc;

use crate::budget::{AdmitKind, SharedBudgetHook};
use crate::jsonrpc::protocol_compat::ProtocolCompat;
use crate::jsonrpc::{OutgoingMessage, PendingReplies, RawJsonRpcMessage, TransportFrame};
use crate::schema::v1::RequestId;

/// Application queue sender. The hook, when set, admits bytes before enqueue.
#[derive(Clone)]
pub struct OutgoingMessageTx {
    inner: mpsc::UnboundedSender<OutgoingMessage>,
    hook: Option<SharedBudgetHook>,
}

impl std::fmt::Debug for OutgoingMessageTx {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OutgoingMessageTx")
            .field("hook", &self.hook.is_some())
            .finish_non_exhaustive()
    }
}

impl OutgoingMessageTx {
    pub(crate) fn new(
        inner: mpsc::UnboundedSender<OutgoingMessage>,
        hook: Option<SharedBudgetHook>,
    ) -> Self {
        Self { inner, hook }
    }

    pub(crate) fn hook(&self) -> Option<SharedBudgetHook> {
        self.hook.clone()
    }

    pub(crate) fn enqueue(&self, message: OutgoingMessage) -> Result<(), crate::Error> {
        send_raw_message(self, message)
    }
}

pub(crate) fn send_raw_message(
    tx: &OutgoingMessageTx,
    mut message: OutgoingMessage,
) -> Result<(), crate::Error> {
    let token = match tx.hook.as_ref() {
        Some(hook) => match budget_admission(&message) {
            Some((kind, bytes)) => {
                let token = hook.admit(kind, bytes)?;
                message.set_budget_token(token);
                Some(token)
            }
            None => None,
        },
        None => None,
    };
    let method = message.budget_method();
    tracing::debug!(?method, bytes = message.budget_bytes(), "send_raw_message");
    if tx.inner.unbounded_send(message).is_err() {
        if let (Some(hook), Some(token)) = (tx.hook.as_ref(), token) {
            hook.rollback(token);
        }
        return Err(crate::util::internal_error(
            "failed to enqueue outgoing JSON-RPC message",
        ));
    }
    Ok(())
}

fn budget_admission(message: &OutgoingMessage) -> Option<(AdmitKind, usize)> {
    let kind = message.admit_kind()?;
    Some((kind, message.budget_bytes().max(1)))
}

pub(crate) fn rollback_token(hook: Option<&SharedBudgetHook>, token: Option<u64>) {
    if let (Some(hook), Some(token)) = (hook, token) {
        hook.rollback(token);
    }
}

/// Outgoing protocol actor: Converts application-level OutgoingMessage to protocol-level RawJsonRpcMessage.
///
/// This actor handles JSON-RPC protocol semantics:
/// - Verifies that outgoing requests still have pending response registrations
/// - Converts OutgoingMessage variants to RawJsonRpcMessage
///
/// This is the protocol layer - it has no knowledge of how messages are transported.
pub(super) async fn outgoing_protocol_actor(
    mut outgoing_rx: mpsc::UnboundedReceiver<OutgoingMessage>,
    pending_replies: PendingReplies,
    transport_tx: mpsc::UnboundedSender<TransportFrame>,
    protocol_compat: ProtocolCompat,
    foreground_done: super::SharedCompletionSignal,
    hook: Option<SharedBudgetHook>,
) -> Result<(), crate::Error> {
    let mut drain_waiters = Vec::new();

    while let Some(message) = outgoing_rx.next().await {
        let budget_token = message.budget_token();
        tracing::debug!(method = message.budget_method(), "outgoing_protocol_actor");

        // Create the message to be sent over the transport
        let (json_rpc_message, destination) = match message {
            OutgoingMessage::CloseAfterDraining { done } => {
                // Reject later sends while preserving every message that was
                // already accepted into this receiver's buffer.
                outgoing_rx.close();
                drain_waiters.push(done);
                continue;
            }
            OutgoingMessage::BatchDispatchComplete { completion } => {
                if let Some(frame) = completion.complete() {
                    transport_tx
                        .unbounded_send(frame)
                        .map_err(crate::Error::into_internal_error)?;
                }
                continue;
            }
            OutgoingMessage::BatchHandlerAttemptComplete { destination } => {
                if let Some(frame) = destination.finish_handler_attempt() {
                    transport_tx
                        .unbounded_send(frame)
                        .map_err(crate::Error::into_internal_error)?;
                }
                continue;
            }
            OutgoingMessage::AbandonedBatchResponse {
                id,
                method,
                destination,
                budget: _,
            } => {
                tracing::warn!(
                    ?id,
                    %method,
                    "Completing abandoned JSON-RPC batch request with Internal Error"
                );
                let fallback = protocol_compat.outgoing_response_to(
                    &id,
                    &method,
                    Err(crate::Error::internal_error().data(format!(
                        "request handler dropped its responder for `{method}`"
                    ))),
                );
                let fallback = RawJsonRpcMessage::response(id, fallback);
                if let Some(frame) = destination.abandon(fallback) {
                    transport_tx
                        .unbounded_send(frame)
                        .map_err(crate::Error::into_internal_error)?;
                }
                continue;
            }
            OutgoingMessage::Request {
                id,
                method,
                untyped,
                remote_style,
                readiness,
                budget: _,
            } => {
                // Requests register their response destination synchronously
                // before entering this queue. EOF removes that registration,
                // so skip work that can no longer receive a response.
                if !pending_replies.contains(&id) {
                    rollback_token(hook.as_ref(), budget_token);
                    continue;
                }

                if let Some(readiness) = readiness {
                    // A route-installation gate may depend on an application
                    // handler that never returns. Foreground success cancels
                    // unresolved gates, but ready gates still publish in FIFO
                    // order; shutdown must never bypass route readiness.
                    // Poll a fresh clone for each gate: a Shared handle that
                    // returned Ready cannot itself be polled a second time.
                    let result =
                        match futures::future::select(Box::pin(readiness), foreground_done.clone())
                            .await
                        {
                            futures::future::Either::Left((result, _)) => result,
                            futures::future::Either::Right(((), _)) => {
                                Err(crate::Error::internal_error()
                                    .data("foreground completed before outgoing request readiness"))
                            }
                        };
                    if let Err(error) = result {
                        tracing::warn!(
                            ?id,
                            %method,
                            ?error,
                            "Outgoing request readiness failed"
                        );
                        if let Some(pending_reply) = pending_replies.remove(&id) {
                            pending_reply.fail(error);
                        }
                        rollback_token(hook.as_ref(), budget_token);
                        continue;
                    }
                }

                if !pending_replies.contains(&id) {
                    rollback_token(hook.as_ref(), budget_token);
                    continue;
                }

                let request = match protocol_compat
                    .outgoing_message(untyped, remote_style)
                    .and_then(|untyped| remote_style.transform_outgoing_message(untyped))
                    .and_then(|untyped| untyped.into_raw_jsonrpc_message(Some(id.clone())))
                {
                    Ok(request) => request,
                    Err(error) => {
                        tracing::warn!(?id, %method, ?error, "Failed to prepare outgoing request");
                        if let Some(pending_reply) = pending_replies.remove(&id) {
                            pending_reply.fail(error);
                        }
                        rollback_token(hook.as_ref(), budget_token);
                        continue;
                    }
                };

                if !pending_replies.contains(&id) {
                    rollback_token(hook.as_ref(), budget_token);
                    continue;
                }

                if let Err(error) = transport_tx.unbounded_send(TransportFrame::Single(request)) {
                    let error = crate::Error::into_internal_error(error);
                    if let Some(pending_reply) = pending_replies.remove(&id) {
                        pending_reply.fail(error.clone());
                    }
                    rollback_token(hook.as_ref(), budget_token);
                    return Err(error);
                }
                continue;
            }
            OutgoingMessage::Notification { untyped, budget: _ } => {
                let messages = match protocol_compat.outgoing_notification(untyped) {
                    Ok(messages) => messages,
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            "Dropping outgoing notification after preparation failed"
                        );
                        rollback_token(hook.as_ref(), budget_token);
                        continue;
                    }
                };

                let mut forwarded = false;
                for untyped in messages {
                    let message = match untyped.into_raw_jsonrpc_message(None) {
                        Ok(message) => message,
                        Err(error) => {
                            tracing::warn!(
                                ?error,
                                "Dropping outgoing notification after serialization failed"
                            );
                            continue;
                        }
                    };
                    if let Err(error) = transport_tx.unbounded_send(TransportFrame::Single(message)) {
                        if !forwarded {
                            rollback_token(hook.as_ref(), budget_token);
                        }
                        return Err(crate::Error::into_internal_error(error));
                    }
                    forwarded = true;
                }
                if !forwarded {
                    rollback_token(hook.as_ref(), budget_token);
                }
                continue;
            }
            OutgoingMessage::Response {
                id,
                method,
                response,
                destination,
                budget: _,
            } => match protocol_compat.outgoing_response_to(&id, &method, response) {
                Ok(value) => {
                    tracing::debug!(?id, "Sending success response");
                    (RawJsonRpcMessage::response(id, Ok(value)), destination)
                }
                Err(error) => {
                    tracing::warn!(?id, %method, ?error, "Sending error response");
                    (RawJsonRpcMessage::response(id, Err(error)), destination)
                }
            },
            OutgoingMessage::UncorrelatedErrorResponse {
                error,
                destination,
                budget: _,
            } => {
                // JSON-RPC reports parse/invalid-request errors with id null when
                // they cannot be correlated to a specific request.
                (
                    RawJsonRpcMessage::response(RequestId::Null, Err(error)),
                    destination,
                )
            }
        };

        if let Some(frame) = destination.complete(json_rpc_message) {
            transport_tx
                .unbounded_send(frame)
                .map_err(crate::Error::into_internal_error)?;
        }
    }

    // Closing the raw queue lets the transport actor finish all buffered
    // writes. The caller separately awaits that transport future before
    // treating the drain as complete.
    drop(transport_tx);
    for done in drain_waiters {
        let _ = done.send(());
    }
    Ok(())
}
