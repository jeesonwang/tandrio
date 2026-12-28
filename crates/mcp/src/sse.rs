use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use http::header::{ACCEPT, CONTENT_TYPE};
use reqwest::header::{HeaderMap, HeaderValue};
use rmcp::model::ServerJsonRpcMessage;
use rmcp::service::{RoleClient, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::config::{McpError, ResolvedHttpConfig};
use crate::http::{custom_headers, normalized_sse_bytes, read_bounded_body, reqwest_client};
use crate::MAX_RPC_MESSAGE_BYTES;

const SSE_EVENT_CHANNEL_CAPACITY: usize = 256;

#[derive(Debug)]
struct SseEvent {
    event: String,
    data: String,
}

struct PostState {
    client: reqwest::Client,
    post_url: String,
    headers: HeaderMap,
    events: mpsc::WeakSender<SseEvent>,
    cancel: CancellationToken,
    exceeded: Arc<AtomicBool>,
}

pub(crate) struct LegacySseTransport {
    post: Arc<PostState>,
    events: mpsc::Receiver<SseEvent>,
    reader: AbortOnDropHandle<()>,
}

impl Drop for LegacySseTransport {
    fn drop(&mut self) {
        self.post.cancel.cancel();
    }
}

pub(crate) async fn connect_legacy_sse(
    resolved: &ResolvedHttpConfig,
    exceeded: Arc<AtomicBool>,
    startup: Duration,
) -> Result<LegacySseTransport, McpError> {
    let client = reqwest_client(startup)?;
    let headers = request_headers(resolved)?;
    let cancel = CancellationToken::new();
    let response = client
        .get(resolved.url())
        .headers(headers.clone())
        .header(ACCEPT, "text/event-stream")
        .send()
        .await
        .map_err(|err| McpError::Transport(err.without_url().to_string()))?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(McpError::AuthRequired("HTTP 401".into()));
    }
    if response.status().is_redirection() {
        return Err(McpError::Transport("SSE redirect is not followed".into()));
    }
    if !response.status().is_success() {
        return Err(McpError::Transport(format!(
            "SSE handshake failed with HTTP {}",
            response.status()
        )));
    }
    let (event_tx, mut event_rx) = mpsc::channel(SSE_EVENT_CHANNEL_CAPACITY);
    // Only the GET reader keeps the channel open. On EOF the handshake or
    // receiver drains queued events and then observes disconnection.
    let events = event_tx.downgrade();
    let reader = AbortOnDropHandle::new(tokio::spawn(read_sse_stream(
        response.bytes_stream(),
        event_tx,
        cancel.clone(),
        Arc::clone(&exceeded),
    )));
    let endpoint = loop {
        let event = event_rx.recv().await;
        if exceeded.load(Ordering::SeqCst) {
            return Err(McpError::CatalogLimit(
                "RPC message exceeds 8 MiB before decode".into(),
            ));
        }
        let event = event
            .ok_or_else(|| McpError::Transport("SSE server did not send an endpoint".into()))?;
        if event.event == "endpoint"
            || (event.event.is_empty()
                && (event.data.starts_with('/') || event.data.starts_with("http")))
        {
            break event.data;
        }
    };
    let post_url = resolve_endpoint(resolved.url(), &endpoint)?;
    Ok(LegacySseTransport {
        post: Arc::new(PostState {
            client,
            post_url,
            headers,
            events,
            cancel,
            exceeded,
        }),
        events: event_rx,
        reader,
    })
}

impl Transport<RoleClient> for LegacySseTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let post = Arc::clone(&self.post);
        async move {
            let body = serde_json::to_vec(&item).map_err(std::io::Error::other)?;
            post.post(body).await
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        loop {
            let event = tokio::select! {
                biased;
                _ = self.post.cancel.cancelled() => return None,
                event = self.events.recv() => event?,
            };
            if event.event == "endpoint" || event.data.is_empty() {
                continue;
            }
            match serde_json::from_str::<ServerJsonRpcMessage>(&event.data) {
                Ok(message) => return Some(message),
                Err(_) if rmcp::model::is_conflicting_json_rpc_envelope(event.data.as_bytes()) => {
                    self.post.cancel.cancel();
                    return None;
                }
                Err(_) => continue,
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.post.cancel.cancel();
        self.reader.abort();
        Ok(())
    }
}

impl PostState {
    async fn post(&self, body: Vec<u8>) -> Result<(), std::io::Error> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(std::io::Error::other("sse transport closed")),
            result = self.send_and_receive(body) => result,
        }
    }

    async fn send_and_receive(&self, body: Vec<u8>) -> std::io::Result<()> {
        let response = self
            .client
            .post(&self.post_url)
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(body)
            .send()
            .await
            .map_err(|err| std::io::Error::other(err.without_url()))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(std::io::Error::other("HTTP 401"));
        }
        if status.is_redirection() {
            return Err(std::io::Error::other("SSE redirect is not followed"));
        }
        if status == reqwest::StatusCode::ACCEPTED || status == reqwest::StatusCode::NO_CONTENT {
            return Ok(());
        }
        if !status.is_success() {
            return Err(std::io::Error::other(format!("HTTP {status}")));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = read_bounded_body(response, &self.exceeded)
            .await
            .map_err(|err| match err {
                rmcp::transport::streamable_http_client::StreamableHttpError::Io(err) => err,
                other => std::io::Error::other(other),
            })?;
        if content_type.contains("text/event-stream") {
            let mut decoder = EventDecoder::default();
            for event in decoder.events(&bytes) {
                self.try_enqueue_event(event?)?;
            }
            // Some legacy servers terminate the last POST event with HTTP EOF.
            if let Some(event) = decoder.finish() {
                self.try_enqueue_event(event)?;
            }
            return Ok(());
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        match serde_json::from_slice::<ServerJsonRpcMessage>(&bytes) {
            Ok(message) => {
                let data = serde_json::to_string(&message).unwrap_or_default();
                self.try_enqueue_event(SseEvent {
                    event: "message".into(),
                    data,
                })?;
                Ok(())
            }
            Err(_) => {
                self.cancel.cancel();
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid JSON-RPC response",
                ))
            }
        }
    }

    fn try_enqueue_event(&self, event: SseEvent) -> std::io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::other("sse transport closed"));
        }
        let events = self
            .events
            .upgrade()
            .ok_or_else(|| std::io::Error::other("sse event channel closed"))?;
        match events.try_send(event) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.cancel.cancel();
                Err(std::io::Error::other("sse event channel full"))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(std::io::Error::other("sse event channel closed"))
            }
        }
    }
}

fn request_headers(resolved: &ResolvedHttpConfig) -> Result<HeaderMap, McpError> {
    let mut headers = HeaderMap::from_iter(custom_headers(resolved)?);
    if let Some(bearer) = resolved.bearer_value() {
        let value = HeaderValue::try_from(format!("Bearer {bearer}")).map_err(|_| {
            McpError::Config(format!(
                "server '{}' has an invalid bearer token",
                resolved.name()
            ))
        })?;
        headers.insert(http::header::AUTHORIZATION, value);
    }
    Ok(headers)
}

fn resolve_endpoint(base: &str, data: &str) -> Result<String, McpError> {
    let base =
        url::Url::parse(base).map_err(|_| McpError::Transport("SSE url is invalid".into()))?;
    let joined = base
        .join(data.trim())
        .map_err(|_| McpError::Transport("SSE endpoint is invalid".into()))?;
    if joined.scheme() != base.scheme()
        || joined.host_str() != base.host_str()
        || joined.port_or_known_default() != base.port_or_known_default()
    {
        return Err(McpError::Transport(
            "SSE endpoint must stay on the configured origin".into(),
        ));
    }
    Ok(joined.to_string())
}

async fn read_sse_stream(
    mut stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
    tx: mpsc::Sender<SseEvent>,
    cancel: CancellationToken,
    exceeded: Arc<AtomicBool>,
) {
    let mut decoder = EventDecoder::default();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            item = stream.next() => match item {
                Some(Ok(chunk)) => chunk,
                _ => return,
            },
        };
        for event in decoder.events(&chunk) {
            let Ok(event) = event else {
                exceeded.store(true, Ordering::SeqCst);
                return;
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = tx.send(event) => if res.is_err() { return; }
            }
        }
    }
}

#[derive(Default)]
struct EventDecoder {
    block: Vec<u8>,
    after_cr: bool,
}

impl EventDecoder {
    fn events<'a>(
        &'a mut self,
        bytes: &'a [u8],
    ) -> impl Iterator<Item = std::io::Result<SseEvent>> + 'a {
        let block = &mut self.block;
        normalized_sse_bytes(bytes, &mut self.after_cr).filter_map(move |byte| {
            if byte == b'\n' && (block.is_empty() || block.last() == Some(&b'\n')) {
                return parse_event(block).map(Ok);
            }
            if block.len() == MAX_RPC_MESSAGE_BYTES {
                return Some(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "RPC message exceeds 8 MiB before decode",
                )));
            }
            block.push(byte);
            None
        })
    }

    fn finish(&mut self) -> Option<SseEvent> {
        parse_event(&mut self.block)
    }
}

fn parse_event(block: &mut Vec<u8>) -> Option<SseEvent> {
    let mut event = "";
    let mut data: Option<String> = None;
    let text = String::from_utf8_lossy(block);
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim_start();
        } else if let Some(rest) = line.strip_prefix("data:") {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            if let Some(value) = &mut data {
                value.push('\n');
                value.push_str(rest);
            } else {
                data = Some(rest.to_owned());
            }
        }
    }
    let parsed = data.map(|data| SseEvent {
        event: event.to_owned(),
        data,
    });
    block.clear();
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fragmented_get_keeps_multiline_data_and_mixed_line_endings() {
        let payload = "event: endpoint\rdata: /rpc\r\r: keepalive\r\nevent: message\ndata: 中文\r\ndata: next\n\r\n";
        let stream = futures::stream::iter(payload.bytes().map(|byte| Ok(Bytes::from(vec![byte]))));
        let (tx, mut rx) = mpsc::channel(4);
        read_sse_stream(stream, tx, CancellationToken::new(), Arc::default()).await;
        let endpoint = rx.recv().await.unwrap();
        assert_eq!(endpoint.event, "endpoint");
        assert_eq!(endpoint.data, "/rpc");
        assert_eq!(rx.recv().await.unwrap().data, "中文\nnext");
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn get_limit_is_per_event_even_when_a_chunk_crosses_the_limit() {
        let mut body = b"data: first\n\ndata: ".to_vec();
        body.resize(MAX_RPC_MESSAGE_BYTES + 1, b'x');
        body.extend_from_slice(b"\n\ndata: last\n\n");
        let stream = futures::stream::iter([Ok(Bytes::from(body))]);
        let (tx, mut rx) = mpsc::channel(3);
        let exceeded = Arc::new(AtomicBool::new(false));
        read_sse_stream(stream, tx, CancellationToken::new(), exceeded.clone()).await;
        assert!(!exceeded.load(Ordering::SeqCst));
        assert_eq!(rx.recv().await.unwrap().data, "first");
        assert!(rx.recv().await.unwrap().data.len() > 8_000_000);
        assert_eq!(rx.recv().await.unwrap().data, "last");
    }

    #[tokio::test]
    async fn get_eof_rejects_a_successful_in_flight_post_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (events, mut rx) = mpsc::channel(1);
        let state = PostState {
            client: reqwest::Client::new(),
            post_url: format!("http://{}/rpc", listener.local_addr().unwrap()),
            headers: HeaderMap::new(),
            events: events.downgrade(),
            cancel: CancellationToken::new(),
            exceeded: Arc::default(),
        };
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n{}") {
                request.push(stream.read_u8().await.unwrap());
            }
            // Finish the GET reader while the POST is awaiting headers.
            read_sse_stream(
                futures::stream::empty(),
                events,
                state.cancel.clone(),
                Arc::default(),
            )
            .await;
            assert!(rx.recv().await.is_none());
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}").await.unwrap();
        };
        let (response, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(state.post(b"{}".to_vec()), server)
        })
        .await
        .unwrap();
        assert_eq!(
            response.unwrap_err().to_string(),
            "sse event channel closed"
        );
    }

    #[tokio::test]
    async fn cancelling_legacy_sse_interrupts_a_post_waiting_for_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (events, _rx) = mpsc::channel(1);
        let state = PostState {
            client: reqwest::Client::new(),
            post_url: format!("http://{}/rpc", listener.local_addr().unwrap()),
            headers: HeaderMap::new(),
            events: events.downgrade(),
            cancel: CancellationToken::new(),
            exceeded: Arc::default(),
        };
        let mut post = Box::pin(state.post(b"{}".to_vec()));
        let (_connection, _) = tokio::select! {
            result = &mut post => panic!("unexpected POST response: {result:?}"),
            connection = listener.accept() => connection.unwrap(),
        };
        state.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), post)
            .await
            .expect("closed transport must stop waiting for POST headers")
            .unwrap_err();
    }

    #[test]
    fn decoder_handles_consecutive_crlf_frames() {
        let payload =
            b"event: message\r\ndata: {\"a\":1}\r\n\r\nevent: message\r\ndata: {\"b\":2}\r\n\r\n";
        let events: Vec<_> = EventDecoder::default()
            .events(payload)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "message");
        assert_eq!(events[0].data, r#"{"a":1}"#);
        assert_eq!(events[1].data, r#"{"b":2}"#);
    }

    #[tokio::test]
    async fn legacy_sse_transport_drop_cancels_and_aborts_reader() {
        let (tx, rx) = mpsc::channel(SSE_EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let reader_cancel = cancel.clone();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        struct Guard(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Guard {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let started = Arc::new(tokio::sync::Notify::new());
        let started_task = Arc::clone(&started);
        let reader = tokio::spawn(async move {
            let _guard = Guard(Some(dropped_tx));
            started_task.notify_one();
            std::future::pending::<()>().await;
            drop(reader_cancel);
        });
        started.notified().await;
        let transport = LegacySseTransport {
            post: Arc::new(PostState {
                client: reqwest::Client::new(),
                post_url: "http://127.0.0.1:9/post".into(),
                headers: HeaderMap::new(),
                events: tx.downgrade(),
                cancel: cancel.clone(),
                exceeded: Arc::new(AtomicBool::new(false)),
            }),
            events: rx,
            reader: AbortOnDropHandle::new(reader),
        };
        drop(transport);
        assert!(cancel.is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("reader task must abort on transport drop")
            .unwrap();
    }

    #[tokio::test]
    async fn post_try_enqueue_event_fails_fast_when_channel_is_full() {
        let (tx, _rx) = mpsc::channel(SSE_EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let state = PostState {
            client: reqwest::Client::new(),
            post_url: "http://127.0.0.1:9/post".into(),
            headers: HeaderMap::new(),
            events: tx.downgrade(),
            cancel: cancel.clone(),
            exceeded: Arc::new(AtomicBool::new(false)),
        };
        for i in 0..SSE_EVENT_CHANNEL_CAPACITY {
            state
                .try_enqueue_event(SseEvent {
                    event: "message".into(),
                    data: format!("{i}"),
                })
                .expect("capacity slot must enqueue");
        }
        let err = state
            .try_enqueue_event(SseEvent {
                event: "message".into(),
                data: "overflow".into(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("full"), "{err}");
        assert!(cancel.is_cancelled());
    }
}
