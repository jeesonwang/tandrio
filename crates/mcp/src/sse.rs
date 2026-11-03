use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use http::header::{ACCEPT, CONTENT_TYPE};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use rmcp::model::ServerJsonRpcMessage;
use rmcp::service::{RoleClient, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::Transport;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{McpError, ResolvedHttpConfig};
use crate::http::reqwest_client;
use crate::MAX_RPC_MESSAGE_BYTES;

#[derive(Debug)]
struct SseEvent {
    event: String,
    data: String,
}

struct PostState {
    client: reqwest::Client,
    post_url: String,
    headers: HeaderMap,
    events: mpsc::UnboundedSender<SseEvent>,
    cancel: CancellationToken,
}

pub(crate) struct LegacySseTransport {
    post: Arc<PostState>,
    events: mpsc::UnboundedReceiver<SseEvent>,
    reader: Option<tokio::task::JoinHandle<()>>,
    cancel: CancellationToken,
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
        .map_err(|err| McpError::Transport(err.to_string()))?;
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
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let stream = response.bytes_stream();
    let reader_cancel = cancel.clone();
    let reader_tx = event_tx.clone();
    let reader_exceeded = Arc::clone(&exceeded);
    let reader = tokio::spawn(async move {
        read_sse_stream(stream, reader_tx, reader_cancel, reader_exceeded).await;
    });
    let endpoint = tokio::time::timeout(startup, async {
        while let Some(event) = event_rx.recv().await {
            if (event.event == "endpoint"
                || event.data.starts_with('/')
                || event.data.starts_with("http"))
                && (event.event == "endpoint" || event.event.is_empty())
            {
                return Some(event.data);
            }
        }
        None
    })
    .await
    .map_err(|_| McpError::Timeout)?
    .ok_or_else(|| McpError::Transport("SSE server did not send an endpoint".into()))?;
    if exceeded.load(Ordering::SeqCst) {
        cancel.cancel();
        return Err(McpError::CatalogLimit(
            "RPC message exceeds 8 MiB before decode".into(),
        ));
    }
    let post_url = resolve_endpoint(resolved.url(), &endpoint)?;
    Ok(LegacySseTransport {
        post: Arc::new(PostState {
            client,
            post_url,
            headers,
            events: event_tx,
            cancel: cancel.clone(),
        }),
        events: event_rx,
        reader: Some(reader),
        cancel,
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
                _ = self.cancel.cancelled() => return None,
                event = self.events.recv() => event?,
            };
            if event.event == "endpoint" || event.data.is_empty() {
                continue;
            }
            match serde_json::from_str::<ServerJsonRpcMessage>(&event.data) {
                Ok(message) => return Some(message),
                Err(_) if rmcp::model::is_conflicting_json_rpc_envelope(event.data.as_bytes()) => {
                    self.cancel.cancel();
                    return None;
                }
                Err(_) => continue,
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.cancel.cancel();
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        Ok(())
    }
}

impl PostState {
    async fn post(&self, body: Vec<u8>) -> Result<(), std::io::Error> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::other("sse transport closed"));
        }
        let response = self
            .client
            .post(&self.post_url)
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(body)
            .send()
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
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
        let bytes = response
            .bytes()
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        if content_type.contains("text/event-stream") {
            for event in events_from_bytes(&bytes) {
                let _ = self.events.send(event);
            }
            return Ok(());
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        match serde_json::from_slice::<ServerJsonRpcMessage>(&bytes) {
            Ok(message) => {
                let data = serde_json::to_string(&message).unwrap_or_default();
                let _ = self.events.send(SseEvent {
                    event: "message".into(),
                    data,
                });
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
}

fn request_headers(resolved: &ResolvedHttpConfig) -> Result<HeaderMap, McpError> {
    let mut headers = HeaderMap::new();
    if let Some(bearer) = resolved.bearer_value() {
        let value = HeaderValue::try_from(format!("Bearer {bearer}")).map_err(|_| {
            McpError::Config(format!(
                "server '{}' has an invalid bearer token",
                resolved.name()
            ))
        })?;
        headers.insert(http::header::AUTHORIZATION, value);
    }
    for (name, value) in resolved.headers() {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|_| {
            McpError::Config(format!(
                "server '{}' has invalid HTTP header name '{name}'",
                resolved.name()
            ))
        })?;
        if header_name == http::header::AUTHORIZATION && resolved.bearer_value().is_some() {
            continue;
        }
        let header_value = HeaderValue::try_from(value.as_str()).map_err(|_| {
            McpError::Config(format!(
                "server '{}' has invalid HTTP header value for '{name}'",
                resolved.name()
            ))
        })?;
        headers.insert(header_name, header_value);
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
    tx: mpsc::UnboundedSender<SseEvent>,
    cancel: CancellationToken,
    exceeded: Arc<AtomicBool>,
) {
    let mut buf = Vec::new();
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            item = stream.next() => item,
        };
        let Some(item) = next else {
            break;
        };
        let Ok(chunk) = item else {
            break;
        };
        if buf.len().saturating_add(chunk.len()) > MAX_RPC_MESSAGE_BYTES {
            exceeded.store(true, Ordering::SeqCst);
            break;
        }
        buf.extend_from_slice(&chunk);
        while let Some((block, consumed)) = split_event(&buf) {
            buf.drain(..consumed);
            let event = parse_event(&String::from_utf8_lossy(&block));
            if tx.send(event).is_err() {
                return;
            }
        }
    }
}

fn split_event(buf: &[u8]) -> Option<(Vec<u8>, usize)> {
    let crlf = find_subsequence(buf, b"\r\n\r\n");
    let lf = find_subsequence(buf, b"\n\n");
    let (pos, sep) = match (crlf, lf) {
        (Some(crlf), Some(lf)) if crlf <= lf => (crlf, 4),
        (Some(crlf), None) => (crlf, 4),
        (_, Some(lf)) => (lf, 2),
        (None, None) => return None,
    };
    Some((buf[..pos].to_vec(), pos + sep))
}

fn events_from_bytes(bytes: &[u8]) -> Vec<SseEvent> {
    let text = String::from_utf8_lossy(bytes);
    text.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(parse_event)
        .collect()
}

fn parse_event(block: &str) -> SseEvent {
    let mut event = String::new();
    let mut data = Vec::new();
    for line in block.split('\n') {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim_start().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            data.push(rest.to_string());
        }
    }
    SseEvent {
        event,
        data: data.join("\n"),
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
