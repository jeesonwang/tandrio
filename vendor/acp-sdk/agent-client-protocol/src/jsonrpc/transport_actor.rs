use std::pin::pin;

// Types re-exported from crate root
use crate::RawJsonRpcResponse as Response;
use crate::jsonrpc::{RawJsonRpcMessage, TransportBatch, TransportBatchEntry, TransportFrame};
use futures::StreamExt as _;

use serde::Deserialize as _;

enum ParsedIncomingLine {
    Single(RawJsonRpcMessage),
    Malformed { raw: String, error: crate::Error },
    Batch(TransportBatch),
}

fn parse_incoming_line(line: &str) -> ParsedIncomingLine {
    let value = match serde_json::from_str::<serde_json::Value>(line) {
        Ok(value) => value,
        Err(_error) => {
            tracing::debug!(bytes = line.len(), "Failed to parse incoming JSON-RPC JSON");
            return ParsedIncomingLine::Malformed {
                raw: line.to_owned(),
                error: crate::Error::parse_error(),
            };
        }
    };

    match value {
        serde_json::Value::Array(entries) if entries.is_empty() => ParsedIncomingLine::Malformed {
            raw: line.to_owned(),
            error: crate::Error::invalid_request(),
        },
        serde_json::Value::Array(entries) => {
            let entries = entries
                .into_iter()
                .map(|entry| match RawJsonRpcMessage::deserialize(&entry) {
                    Ok(message) => TransportBatchEntry::message(message),
                    Err(_error) => {
                        tracing::debug!("Invalid JSON-RPC batch entry");
                        TransportBatchEntry::malformed(entry, crate::Error::invalid_request())
                    }
                })
                .collect::<Vec<_>>();

            ParsedIncomingLine::Batch(
                TransportBatch::from_entries(entries)
                    .expect("a parsed non-empty JSON array retains at least one entry"),
            )
        }
        value => match serde_json::from_value(value) {
            Ok(message) => ParsedIncomingLine::Single(message),
            Err(_error) => {
                tracing::debug!("Invalid JSON-RPC message");
                ParsedIncomingLine::Malformed {
                    raw: line.to_owned(),
                    error: crate::Error::invalid_request(),
                }
            }
        },
    }
}

impl TransportFrame {
    /// Parse one JSON-RPC wire value while preserving batch boundaries.
    ///
    /// Every malformed value is retained as an explicit malformed frame or
    /// batch entry. Standalone malformed input keeps its original text; batch
    /// entries keep their parsed JSON values, source order, and batch boundary,
    /// though reserialization may normalize whitespace. Protocol actors decide
    /// whether a malformed value is call-shaped and requires an Error Response.
    #[must_use]
    pub fn parse_json(input: &str) -> Self {
        match parse_incoming_line(input) {
            ParsedIncomingLine::Single(message) => Self::Single(message),
            ParsedIncomingLine::Malformed { raw, error } => Self::Malformed { raw, error },
            ParsedIncomingLine::Batch(batch) => Self::Batch(batch),
        }
    }

    /// Serialize this frame to its JSON-RPC wire representation.
    ///
    /// # Errors
    ///
    /// Returns an internal error if a valid message or batch cannot be
    /// serialized. Malformed frames return their original wire text unchanged.
    pub fn to_json(&self) -> Result<String, crate::Error> {
        match self {
            Self::Single(message) => {
                serde_json::to_string(message).map_err(crate::Error::into_internal_error)
            }
            Self::Malformed { raw, .. } => Ok(raw.clone()),
            Self::Batch(batch) => {
                serde_json::to_string(batch).map_err(crate::Error::into_internal_error)
            }
        }
    }
}

/// Transport outgoing actor for line streams: serializes [`TransportFrame`] values and yields
/// lines.
///
/// This is a line-based variant of `transport_outgoing_actor` that works with a Sink<String>
/// instead of an AsyncWrite byte stream. This enables interception of lines before they are
/// written to the underlying transport.
///
/// This actor handles transport mechanics:
/// - Serializes single messages, malformed values, and batches to JSON strings
/// - Yields newline-terminated strings
/// - Handles serialization errors
///
/// This is the transport layer - it has no knowledge of protocol semantics (IDs, correlation, etc.).
async fn transport_outgoing_frames_actor(
    transport_rx: impl futures::Stream<Item = impl Into<super::routed::RoutedFrame>>,
    outgoing_lines: impl futures::Sink<String, Error = std::io::Error>,
    hook: Option<crate::budget::SharedBudgetHook>,
) -> Result<(), crate::Error> {
    use super::routed::{FrameReceipt, ResponseOwner, RoutedFrame};
    use futures::SinkExt;
    let mut transport_rx = pin!(transport_rx);
    // Keep the physically pending frame outside the sink's lifetime. Dropping
    // this future retires the sink's bytes before the frame's budget hold.
    let mut active_owned: Option<RoutedFrame>;
    let mut outgoing_lines = pin!(outgoing_lines);

    while let Some(frame) = transport_rx.next().await {
        let routed = frame.into();
        if matches!(
            routed.receipt,
            FrameReceipt::Notification(_) | FrameReceipt::Responses(_)
        ) {
            active_owned = Some(routed);
            let owning = active_owned.as_ref().expect("owned physical frame");
            if hook.as_ref().is_some_and(|hook| match &owning.receipt {
                FrameReceipt::Notification(owner) => !owner.belongs_to(hook),
                FrameReceipt::Responses(owner) => !owner.belongs_to(hook),
                _ => false,
            }) {
                return Err(crate::util::internal_error("physical frame owner mismatch"));
            }
            outgoing_lines
                .send(owning.frame.to_json()?)
                .await
                .map_err(crate::Error::into_internal_error)?;
            let RoutedFrame { frame, receipt } = active_owned.take().expect("flushed frame");
            drop(frame);
            match receipt {
                FrameReceipt::Notification(owner) => owner.written(),
                FrameReceipt::Responses(owner) => owner.written()?,
                _ => unreachable!("only owned frames enter this branch"),
            }
            continue;
        }
        let RoutedFrame { frame, receipt } = routed;
        let sdk_response = matches!(receipt, FrameReceipt::SdkResponse);
        let mut account = flush_account(&frame);
        if hook.as_ref().is_some_and(|h| h.exact_notifications()) {
            account.notifications = 0;
        }
        let raw_owner = if !sdk_response
            && !account.responses.is_empty()
            && let Some(hook) = hook.as_ref()
        {
            let mut keys = std::mem::take(&mut account.responses);
            if let Some(tokens) = hook.claim_raw_responses(&mut keys) {
                Some(ResponseOwner::from_claim(hook.clone(), tokens))
            } else {
                account.responses = keys;
                None
            }
        } else {
            None
        };
        let flushed = |owner: Option<ResponseOwner>| -> Result<(), crate::Error> {
            if let Some(owner) = owner {
                owner.written()?;
            }
            if let Some(hook) = hook.as_ref() {
                if sdk_response {
                    hook.flushed_sdk_response(&account);
                } else {
                    hook.flushed(&account);
                }
            }
            Ok(())
        };
        let json_rpc_message = match frame {
            TransportFrame::Single(message) => message,
            TransportFrame::Malformed { raw, .. } => {
                let raw = malformed_line_value(raw)?;
                tracing::trace!(bytes = raw.len(), "Relaying invalid JSON-RPC value");
                outgoing_lines
                    .send(raw)
                    .await
                    .map_err(crate::Error::into_internal_error)?;
                flushed(raw_owner)?;
                continue;
            }
            TransportFrame::Batch(batch) => {
                let line =
                    serde_json::to_string(&batch).map_err(crate::Error::into_internal_error)?;
                tracing::trace!(bytes = line.len(), "Sending JSON-RPC batch");
                outgoing_lines
                    .send(line)
                    .await
                    .map_err(crate::Error::into_internal_error)?;
                flushed(raw_owner)?;
                continue;
            }
        };
        match serde_json::to_string(&json_rpc_message) {
            Ok(line) => {
                tracing::trace!(bytes = line.len(), "Sending JSON-RPC message");
                outgoing_lines
                    .send(line)
                    .await
                    .map_err(crate::Error::into_internal_error)?;
                flushed(raw_owner)?;
            }

            Err(serialization_error) => {
                drop(raw_owner);
                if let Some(hook) = hook.as_ref() {
                    if sdk_response {
                        hook.discarded_sdk_response(&account);
                    } else {
                        hook.discarded(&account);
                    }
                }
                match json_rpc_message {
                    RawJsonRpcMessage::Request(_) | RawJsonRpcMessage::Notification(_) => {
                        tracing::error!(
                            ?serialization_error,
                            "Failed to serialize request, ignoring"
                        );
                    }
                    RawJsonRpcMessage::Response(response) => {
                        let id = match response {
                            Response::Result { id, .. } | Response::Error { id, .. } => id,
                        };
                        tracing::error!(
                            ?serialization_error,
                            ?id,
                            "Failed to serialize response, sending internal_error instead"
                        );
                        let error_line = serde_json::to_string(&RawJsonRpcMessage::response(
                            id.clone(),
                            Err(crate::Error::internal_error()),
                        ))
                        .unwrap();
                        let admitted = if let Some(hook) = hook.as_ref() {
                            let key = crate::budget::response_admit_key(&id);
                            match hook.admit_sdk_response(key.clone(), error_line.len().max(1)) {
                                Ok(token) => Some((token, key)),
                                Err(error) => {
                                    tracing::error!(?error, "fallback error exceeded the budget");
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        if hook.is_some() && admitted.is_none() {
                            continue;
                        }
                        match outgoing_lines.send(error_line).await {
                            Ok(()) => {
                                if let (Some(hook), Some((_, key))) = (hook.as_ref(), admitted) {
                                    let mut fallback = crate::budget::FlushAccount::default();
                                    fallback.responses.push(key);
                                    hook.flushed_sdk_response(&fallback);
                                }
                            }
                            Err(error) => {
                                if let (Some(hook), Some((token, _))) = (hook.as_ref(), admitted) {
                                    hook.rollback(token);
                                }
                                return Err(crate::Error::into_internal_error(error));
                            }
                        }
                    }
                }
            }
        }
    }
    outgoing_lines
        .close()
        .await
        .map_err(crate::Error::into_internal_error)
}

/// A newline writer whose sink close reaches the actual write half. An unfold
/// sink can flush each line, but has no way to forward `AsyncWrite::close`.
pub(super) struct LineWriter<W> {
    writer: std::pin::Pin<Box<W>>,
    bytes: Vec<u8>,
    written: usize,
    closing: bool,
}

impl<W> LineWriter<W> {
    pub(super) fn new(writer: W) -> Self {
        Self {
            writer: Box::pin(writer),
            bytes: Vec::new(),
            written: 0,
            closing: false,
        }
    }
}

impl<W: futures::AsyncWrite> futures::Sink<String> for LineWriter<W> {
    type Error = std::io::Error;

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }

    fn start_send(self: std::pin::Pin<&mut Self>, line: String) -> Result<(), Self::Error> {
        let this = self.get_mut();
        this.bytes = line.into_bytes();
        this.bytes.push(b'\n');
        this.written = 0;
        Ok(())
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        while this.written < this.bytes.len() {
            let count = futures::ready!(
                this.writer
                    .as_mut()
                    .poll_write(cx, &this.bytes[this.written..])
            )?;
            if count == 0 {
                return std::task::Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            this.written += count;
        }
        // No later write reuses this buffer. Release it before the outgoing
        // actor returns the frame's physical accounting hold.
        this.bytes = Vec::new();
        this.written = 0;
        this.writer.as_mut().poll_flush(cx)
    }

    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        if !self.closing {
            futures::ready!(self.as_mut().poll_flush(cx))?;
            self.closing = true;
        }
        self.get_mut().writer.as_mut().poll_close(cx)
    }
}

fn flush_account(frame: &TransportFrame) -> crate::budget::FlushAccount {
    use crate::budget::FlushAccount;

    let mut account = FlushAccount::default();
    match frame {
        TransportFrame::Single(message) => note_flushed_message(&mut account, message),
        TransportFrame::Batch(batch) => {
            for entry in batch.entries() {
                match entry {
                    crate::jsonrpc::TransportBatchEntry::Message(message) => {
                        note_flushed_message(&mut account, message);
                    }
                    crate::jsonrpc::TransportBatchEntry::Malformed { .. } => account.others += 1,
                }
            }
        }
        TransportFrame::Malformed { .. } => account.others += 1,
    }
    account
}

fn note_flushed_message(account: &mut crate::budget::FlushAccount, message: &RawJsonRpcMessage) {
    use crate::budget::response_admit_key;

    match message {
        RawJsonRpcMessage::Notification(_) => account.notifications += 1,
        RawJsonRpcMessage::Request(_) => account.requests += 1,
        RawJsonRpcMessage::Response(response) => {
            let id = match response {
                crate::jsonrpc::RawJsonRpcResponse::Result { id, .. }
                | crate::jsonrpc::RawJsonRpcResponse::Error { id, .. } => response_admit_key(id),
            };
            account.responses.push(id);
        }
    }
}

fn malformed_line_value(raw: String) -> Result<String, crate::Error> {
    if !raw.contains('\r') && !raw.contains('\n') {
        return Ok(raw);
    }

    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value) => serde_json::to_string(&value),
        Err(_) => serde_json::to_string(&raw),
    }
    .map_err(crate::Error::into_internal_error)
}

pub(super) async fn transport_outgoing_lines_actor(
    transport_rx: impl futures::Stream<Item = impl Into<super::routed::RoutedFrame>>,
    outgoing_lines: impl futures::Sink<String, Error = std::io::Error>,
    hook: Option<crate::budget::SharedBudgetHook>,
) -> Result<(), crate::Error> {
    // The physical sink is consumed by the actor. Only its completed return,
    // never dropping this future, can publish a terminal receipt.
    let result = transport_outgoing_frames_actor(transport_rx, outgoing_lines, hook.clone()).await;
    if let Some(hook) = hook {
        hook.transport_terminated(if result.is_ok() {
            crate::budget::TransportTermination::Closed
        } else {
            crate::budget::TransportTermination::Failed
        });
    }
    result
}

/// Transport incoming actor for line streams: parses lines into [`TransportFrame`] values.
///
/// This is a line-based variant of `transport_incoming_actor` that works with a
/// Stream<Item = io::Result<String>> instead of an AsyncRead byte stream. This enables
/// interception of lines before they are parsed.
///
/// This actor handles transport mechanics:
/// - Reads lines from the stream
/// - Parses individual messages and retains batch arrays in entry order
/// - Handles malformed JSON, empty batches, and invalid batch entries
///
/// This is the transport layer - it has no knowledge of protocol semantics.
pub(super) async fn transport_incoming_lines_actor(
    incoming_lines: impl futures::Stream<Item = std::io::Result<String>>,
    transport_tx: impl Into<super::routed::Sender>,
    hook: Option<crate::budget::SharedBudgetHook>,
) -> Result<(), crate::Error> {
    let transport_tx = transport_tx.into();
    let mut incoming_lines = pin!(incoming_lines);
    while let Some(line_result) = incoming_lines.next().await {
        let line = line_result.map_err(crate::Error::into_internal_error)?;
        tracing::trace!(bytes = line.len(), "Received JSON-RPC message");
        // Do not charge the shared content budget under the transport lock.
        // Replay and event reservations already hold that budget, and taking it
        // here deadlocks a paused writer against the next inbound line.
        let _ = &hook;
        match parse_incoming_line(&line) {
            ParsedIncomingLine::Single(message) => {
                transport_tx
                    .unbounded_send(TransportFrame::Single(message))
                    .map_err(crate::Error::into_internal_error)?;
            }
            ParsedIncomingLine::Malformed { raw, error } => {
                transport_tx
                    .unbounded_send(TransportFrame::Malformed { raw, error })
                    .map_err(crate::Error::into_internal_error)?;
            }
            ParsedIncomingLine::Batch(entries) => {
                transport_tx
                    .unbounded_send(TransportFrame::Batch(entries))
                    .map_err(crate::Error::into_internal_error)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::ErrorCode;

    #[derive(Default)]
    struct PendingCloseWriter {
        bytes: Vec<u8>,
        close_polls: usize,
    }

    impl futures::AsyncWrite for PendingCloseWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.bytes.extend_from_slice(bytes);
            std::task::Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            assert_eq!(self.close_polls, 0, "do not flush again during shutdown");
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.close_polls += 1;
            if self.close_polls == 1 {
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(Ok(()))
            }
        }
    }

    #[test]
    fn byte_writer_flushes_then_continues_pending_shutdown_without_reflushing() {
        use futures::SinkExt as _;
        let mut sink = LineWriter::new(PendingCloseWriter::default());
        futures::executor::block_on(async {
            sink.send("line".to_string()).await.unwrap();
            sink.close().await.unwrap();
        });
        assert_eq!(sink.writer.bytes, b"line\n");
        assert_eq!(sink.writer.close_polls, 2);
    }

    #[test]
    fn parses_batch_entries_independently() {
        let ParsedIncomingLine::Batch(batch) = parse_incoming_line(
            r#"[
                {"jsonrpc":"2.0","id":1,"method":"one","params":{}},
                17,
                {"jsonrpc":"2.0","method":"two","params":{}}
            ]"#,
        ) else {
            panic!("expected a JSON-RPC batch");
        };

        let entries = batch.iter_results().collect::<Vec<_>>();
        assert_eq!(entries.len(), 3);
        assert!(matches!(entries[0], Ok(RawJsonRpcMessage::Request(_))));
        assert_eq!(entries[1].unwrap_err().code, ErrorCode::InvalidRequest);
        assert!(matches!(entries[2], Ok(RawJsonRpcMessage::Notification(_))));
    }

    #[test]
    fn preserves_every_invalid_member_of_response_batches() {
        let ParsedIncomingLine::Batch(batch) = parse_incoming_line(
            r#"[
                {"jsonrpc":"2.0","id":1,"result":{"ok":true}},
                17,
                {"jsonrpc":"2.0","id":2,"result":null,"error":{"code":-32603,"message":"Internal error"}},
                {"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"Internal error"}}
            ]"#,
        ) else {
            panic!("expected a JSON-RPC batch");
        };

        let entries = batch.iter_results().collect::<Vec<_>>();
        assert_eq!(entries.len(), 4);
        assert!(matches!(entries[0], Ok(RawJsonRpcMessage::Response(_))));
        assert_eq!(entries[1].unwrap_err().code, ErrorCode::InvalidRequest);
        assert_eq!(entries[2].unwrap_err().code, ErrorCode::InvalidRequest);
        assert!(matches!(entries[3], Ok(RawJsonRpcMessage::Response(_))));
    }

    #[test]
    fn preserves_invalid_value_beside_malformed_response() {
        let ParsedIncomingLine::Batch(batch) = parse_incoming_line(
            r#"[
                17,
                {"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-32603,"message":"Internal error"}}
            ]"#,
        ) else {
            panic!("expected a JSON-RPC batch");
        };

        let entries = batch.iter_results().collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].unwrap_err().code, ErrorCode::InvalidRequest);
        assert_eq!(entries[1].unwrap_err().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn preserves_entirely_malformed_response_shaped_batch() {
        let ParsedIncomingLine::Batch(batch) = parse_incoming_line(
            r#"[
                {"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-32603,"message":"Internal error"}}
            ]"#,
        ) else {
            panic!("expected a retained JSON-RPC batch");
        };

        let entries = batch.iter_results().collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].unwrap_err().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn preserves_invalid_call_shaped_member_beside_response() {
        let ParsedIncomingLine::Batch(batch) = parse_incoming_line(
            r#"[
                {"jsonrpc":"2.0","id":1,"result":null},
                {"jsonrpc":"2.0","method":1}
            ]"#,
        ) else {
            panic!("expected a JSON-RPC batch");
        };

        let entries = batch.iter_results().collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        assert!(matches!(entries[0], Ok(RawJsonRpcMessage::Response(_))));
        assert_eq!(entries[1].unwrap_err().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn preserves_malformed_response_shaped_member_beside_request() {
        let ParsedIncomingLine::Batch(batch) = parse_incoming_line(
            r#"[
                {"jsonrpc":"2.0","id":1,"method":"one","params":{}},
                {"jsonrpc":"2.0","id":2,"result":null,"error":{"code":-32603,"message":"Internal error"}}
            ]"#,
        ) else {
            panic!("expected a JSON-RPC batch");
        };

        let entries = batch.iter_results().collect::<Vec<_>>();
        assert_eq!(entries.len(), 2);
        assert!(matches!(entries[0], Ok(RawJsonRpcMessage::Request(_))));
        assert_eq!(entries[1].unwrap_err().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn preserves_malformed_standalone_response() {
        let ParsedIncomingLine::Malformed { error, .. } = parse_incoming_line(
            r#"{"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-32603,"message":"Internal error"}}"#,
        ) else {
            panic!("expected one retained invalid response");
        };

        assert_eq!(error.code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn preserves_malformed_call_shaped_standalone_message() {
        let ParsedIncomingLine::Malformed { error, .. } =
            parse_incoming_line(r#"{"jsonrpc":"2.0","id":1,"method":"one","result":null}"#)
        else {
            panic!("expected one invalid-request error");
        };

        assert_eq!(error.code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn parses_valid_standalone_response() {
        assert!(matches!(
            parse_incoming_line(r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#),
            ParsedIncomingLine::Single(RawJsonRpcMessage::Response(_))
        ));
    }

    #[test]
    fn all_invalid_batch_defaults_to_call_errors() {
        let ParsedIncomingLine::Batch(batch) = parse_incoming_line("[1, 2, 3]") else {
            panic!("expected a JSON-RPC batch");
        };

        assert_eq!(batch.len(), 3);
        assert!(
            batch
                .iter_results()
                .all(|entry| entry.unwrap_err().code == ErrorCode::InvalidRequest)
        );
    }

    #[test]
    fn empty_batch_is_an_invalid_request() {
        let ParsedIncomingLine::Malformed { raw, error } = parse_incoming_line("[]") else {
            panic!("expected one invalid-request error");
        };

        assert_eq!(raw, "[]");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn malformed_json_is_a_parse_error() {
        let ParsedIncomingLine::Malformed { raw, error } = parse_incoming_line("[") else {
            panic!("expected one parse error");
        };

        assert_eq!(raw, "[");
        assert_eq!(error.code, ErrorCode::ParseError);
    }

    #[test]
    fn valid_json_with_an_invalid_envelope_is_an_invalid_request() {
        let ParsedIncomingLine::Malformed { raw, error } = parse_incoming_line("17") else {
            panic!("expected one invalid-request error");
        };

        assert_eq!(raw, "17");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
    }

    #[tokio::test]
    async fn multiline_malformed_frame_is_written_as_one_line_value() {
        let raw = "not json\r\n{\"jsonrpc\":\"2.0\",\"method\":\"injected\"}".to_string();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let outgoing = futures::sink::unfold(captured.clone(), |captured, line| async move {
            captured.lock().unwrap().push(line);
            Ok::<_, std::io::Error>(captured)
        });

        transport_outgoing_frames_actor(
            futures::stream::iter([TransportFrame::Malformed {
                raw: raw.clone(),
                error: crate::Error::parse_error(),
            }]),
            outgoing,
        )
        .await
        .unwrap();

        let lines = captured.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains('\r') && !lines[0].contains('\n'));
        assert_eq!(serde_json::from_str::<String>(&lines[0]).unwrap(), raw);
    }

    #[test]
    fn multiline_invalid_json_rpc_value_is_compacted_without_changing_value() {
        let raw = "{\n  \"jsonrpc\": \"2.0\",\n  \"method\": 1\n}".to_string();
        let expected = serde_json::from_str::<serde_json::Value>(&raw).unwrap();
        let line = malformed_line_value(raw).unwrap();

        assert!(!line.contains('\r') && !line.contains('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            expected
        );
    }
}
