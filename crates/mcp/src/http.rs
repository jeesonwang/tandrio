use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use http::{HeaderName, HeaderValue, StatusCode};
use reqwest::header::ACCEPT;
use rmcp::model::{ClientJsonRpcMessage, JsonRpcMessage, ServerJsonRpcMessage};
use rmcp::transport::common::client_side_sse::NeverRetry;
use rmcp::transport::common::http_header::{
    EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_SESSION_ID, JSON_MIME_TYPE,
};
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, SseError, StreamableHttpClient, StreamableHttpClientTransportConfig,
    StreamableHttpError, StreamableHttpPostResponse,
};
use rmcp::transport::StreamableHttpClientTransport;
use sse_stream::{Sse, SseStream};

use crate::config::{McpError, ResolvedHttpConfig};
use crate::MAX_RPC_MESSAGE_BYTES;

const STABLE_STREAM_THRESHOLD: Duration = Duration::from_secs(2);
const BASE_DELAY: Duration = Duration::from_millis(500);
const MAX_DELAY: Duration = Duration::from_secs(30);

#[derive(Default)]
struct ThrottleState {
    last_established: Option<tokio::time::Instant>,
    consecutive_rapid: u32,
}

impl ThrottleState {
    fn delay_for_attempt(attempt: u32) -> Duration {
        let exp = attempt.saturating_sub(2).min(6);
        (BASE_DELAY * 2u32.pow(exp)).min(MAX_DELAY)
    }

    fn plan_delay(&mut self, now: tokio::time::Instant) -> Option<Duration> {
        let rapid = self
            .last_established
            .is_some_and(|at| now.saturating_duration_since(at) < STABLE_STREAM_THRESHOLD);
        if rapid {
            self.consecutive_rapid = self.consecutive_rapid.saturating_add(1);
        } else {
            self.consecutive_rapid = 0;
        }
        if self.consecutive_rapid < 2 {
            None
        } else {
            Some(Self::delay_for_attempt(self.consecutive_rapid))
        }
    }

    fn mark_established(&mut self, at: tokio::time::Instant) {
        self.last_established = Some(at);
    }
}

#[derive(Clone)]
pub(crate) struct BoundedHttpClient {
    inner: reqwest::Client,
    exceeded: Arc<AtomicBool>,
    throttle: Arc<Mutex<ThrottleState>>,
}

impl BoundedHttpClient {
    fn new(inner: reqwest::Client, exceeded: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            exceeded,
            throttle: Arc::new(Mutex::new(ThrottleState::default())),
        }
    }

    async fn throttle_get_stream(&self) {
        let delay = {
            let mut state = self.throttle.lock().unwrap_or_else(|err| err.into_inner());
            state.plan_delay(tokio::time::Instant::now())
        };
        if let Some(delay) = delay {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
    }

    fn mark_stream_established(&self) {
        self.throttle
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .mark_established(tokio::time::Instant::now());
    }
}

pub(crate) fn reqwest_client(connect_timeout: Duration) -> Result<reqwest::Client, McpError> {
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .build()
        .map_err(|err| McpError::Transport(err.to_string()))
}

pub(crate) fn http_transport(
    resolved: &ResolvedHttpConfig,
    exceeded: Arc<AtomicBool>,
) -> Result<StreamableHttpClientTransport<BoundedHttpClient>, McpError> {
    let connect_timeout = Duration::from_secs(resolved.startup_timeout_sec());
    let inner = reqwest_client(connect_timeout)?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(resolved.url().to_string());
    config.auth_header = resolved.bearer_value().map(str::to_owned);
    config.custom_headers = custom_headers(resolved)?;
    config.retry_config = Arc::new(NeverRetry::default());
    config.reinit_on_expired_session = false;
    config.max_sse_event_size = MAX_RPC_MESSAGE_BYTES;
    config.allow_stateless = true;
    Ok(StreamableHttpClientTransport::with_client(
        BoundedHttpClient::new(inner, exceeded),
        config,
    ))
}

fn custom_headers(
    resolved: &ResolvedHttpConfig,
) -> Result<HashMap<HeaderName, HeaderValue>, McpError> {
    let mut headers = HashMap::new();
    let skip_authorization = resolved.bearer_value().is_some();
    for (name, value) in resolved.headers() {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|_| {
            McpError::Config(format!(
                "server '{}' has invalid HTTP header name '{name}'",
                resolved.name()
            ))
        })?;
        if skip_authorization && header_name == AUTHORIZATION {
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

fn limit_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "MCP JSON-RPC message exceeds 8 MiB",
    )
}

fn apply_custom_headers(
    mut builder: reqwest::RequestBuilder,
    custom_headers: HashMap<HeaderName, HeaderValue>,
) -> Result<reqwest::RequestBuilder, StreamableHttpError<reqwest::Error>> {
    for (name, value) in custom_headers {
        builder = builder.header(name, value);
    }
    Ok(builder)
}

fn classify_status(
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Result<(), StreamableHttpError<reqwest::Error>> {
    if status == StatusCode::UNAUTHORIZED {
        let header = headers
            .get(WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        return Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(
            header,
        )));
    }
    if status == StatusCode::FORBIDDEN {
        return Err(StreamableHttpError::UnexpectedServerResponse(
            format!("HTTP {status} forbidden").into(),
        ));
    }
    if status.is_redirection() {
        return Err(StreamableHttpError::UnexpectedServerResponse(
            format!("HTTP {status} redirect is not followed").into(),
        ));
    }
    Ok(())
}

fn content_type(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

fn is_json(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| value.as_bytes().starts_with(JSON_MIME_TYPE.as_bytes()))
}

fn is_sse(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| {
        value
            .as_bytes()
            .starts_with(EVENT_STREAM_MIME_TYPE.as_bytes())
    })
}

fn parse_json_rpc_error(body: &str) -> Option<ServerJsonRpcMessage> {
    match serde_json::from_str::<ServerJsonRpcMessage>(body) {
        Ok(message @ JsonRpcMessage::Error(_)) => Some(message),
        _ => None,
    }
}

struct EventByteLimiter {
    max: usize,
    current: usize,
    last_was_break: bool,
    pending_cr: bool,
}

impl EventByteLimiter {
    fn new(max: usize) -> Self {
        Self {
            max,
            current: 0,
            last_was_break: false,
            pending_cr: false,
        }
    }

    fn observe(&mut self, chunk: &[u8]) -> Result<(), ()> {
        for &byte in chunk {
            self.observe_byte(byte)?;
        }
        Ok(())
    }

    fn observe_byte(&mut self, byte: u8) -> Result<(), ()> {
        // SSE line breaks are LF, CR, or CRLF. CRLF is one terminator, so a
        // pending CR plus LF must not look like two consecutive breaks.
        if self.pending_cr && byte == b'\n' {
            self.pending_cr = false;
            return Ok(());
        }
        self.pending_cr = byte == b'\r';
        if byte == b'\r' || byte == b'\n' {
            if self.last_was_break {
                self.current = 0;
            } else {
                self.add(1)?;
            }
            self.last_was_break = true;
            return Ok(());
        }
        self.last_was_break = false;
        self.add(1)
    }

    fn add(&mut self, n: usize) -> Result<(), ()> {
        self.current = self.current.saturating_add(n);
        if self.current > self.max {
            Err(())
        } else {
            Ok(())
        }
    }
}

fn bounded_sse_stream(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
    exceeded: Arc<AtomicBool>,
    max_size: usize,
) -> BoxStream<'static, Result<Sse, SseError>> {
    let mut limiter = EventByteLimiter::new(max_size);
    let limited = stream.map(move |item| match item {
        Ok(chunk) => {
            if limiter.observe(&chunk).is_err() {
                exceeded.store(true, Ordering::SeqCst);
                Err(limit_error())
            } else {
                Ok(chunk)
            }
        }
        Err(err) => Err(std::io::Error::other(err)),
    });
    SseStream::from_bytes_stream(limited).boxed()
}

async fn read_json_body(
    response: reqwest::Response,
    exceeded: &AtomicBool,
) -> Result<Vec<u8>, StreamableHttpError<reqwest::Error>> {
    if let Some(len) = response.content_length() {
        if len as usize > MAX_RPC_MESSAGE_BYTES {
            exceeded.store(true, Ordering::SeqCst);
            return Err(StreamableHttpError::Io(limit_error()));
        }
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(StreamableHttpError::Client)?;
        if body.len().saturating_add(chunk.len()) > MAX_RPC_MESSAGE_BYTES {
            exceeded.store(true, Ordering::SeqCst);
            return Err(StreamableHttpError::Io(limit_error()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl StreamableHttpClient for BoundedHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            MAX_RPC_MESSAGE_BYTES,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let mut request = self
            .inner
            .post(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        if let Some(auth_header) = auth_header {
            request = request.bearer_auth(auth_header);
        }
        request = apply_custom_headers(request, custom_headers)?;
        let session_was_attached = session_id.is_some();
        if let Some(session_id) = session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        let response = request.json(&message).send().await?;
        classify_status(response.status(), response.headers())?;
        let status = response.status();
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status == StatusCode::NOT_FOUND && session_was_attached {
            return Err(StreamableHttpError::SessionExpired);
        }
        let content_type = content_type(response.headers());
        let content_length = response.content_length();
        let session_id = response
            .headers()
            .get(HEADER_SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if status.is_success()
            && content_length == Some(0)
            && matches!(
                message,
                ClientJsonRpcMessage::Notification(_)
                    | ClientJsonRpcMessage::Response(_)
                    | ClientJsonRpcMessage::Error(_)
            )
        {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if !status.is_success() {
            let body = read_json_body(response, &self.exceeded)
                .await
                .unwrap_or_else(|_| b"<failed to read response body>".to_vec());
            let body = String::from_utf8_lossy(&body).into_owned();
            if is_json(content_type.as_deref()) {
                if let Some(message) = parse_json_rpc_error(&body) {
                    return Ok(StreamableHttpPostResponse::Json(message, session_id));
                }
            }
            return Err(StreamableHttpError::UnexpectedServerResponse(
                format!("HTTP {status}: {body}").into(),
            ));
        }
        if is_sse(content_type.as_deref()) {
            let max_size = max_sse_event_size.min(MAX_RPC_MESSAGE_BYTES);
            let event_stream = bounded_sse_stream(
                response.bytes_stream(),
                Arc::clone(&self.exceeded),
                max_size,
            );
            return Ok(StreamableHttpPostResponse::Sse(event_stream, session_id));
        }
        if is_json(content_type.as_deref()) {
            let body = read_json_body(response, &self.exceeded).await?;
            if body.iter().all(u8::is_ascii_whitespace)
                && !matches!(message, ClientJsonRpcMessage::Request(_))
            {
                return Ok(StreamableHttpPostResponse::Accepted);
            }
            match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                Ok(response) => Ok(StreamableHttpPostResponse::Json(response, session_id)),
                Err(_) => Err(StreamableHttpError::UnexpectedServerResponse(
                    "invalid JSON-RPC response".into(),
                )),
            }
        } else {
            Err(StreamableHttpError::UnexpectedContentType(content_type))
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        let mut request = self.inner.delete(uri.as_ref());
        if let Some(auth_header) = auth_token {
            request = request.bearer_auth(auth_header);
        }
        request = request.header(HEADER_SESSION_ID, session.as_ref());
        request = apply_custom_headers(request, custom_headers)?;
        let response = request.send().await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Ok(());
        }
        classify_status(response.status(), response.headers())?;
        let _ = response.error_for_status()?;
        Ok(())
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
            MAX_RPC_MESSAGE_BYTES,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        if self.exceeded.load(Ordering::SeqCst) {
            return Err(StreamableHttpError::Io(limit_error()));
        }
        self.throttle_get_stream().await;
        if self.exceeded.load(Ordering::SeqCst) {
            return Err(StreamableHttpError::Io(limit_error()));
        }
        let mut request = self
            .inner
            .get(uri.as_ref())
            .header(ACCEPT, [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "));
        if let Some(session_id) = session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        if let Some(last_event_id) = last_event_id {
            request = request.header(HEADER_LAST_EVENT_ID, last_event_id);
        }
        if let Some(auth_header) = auth_token {
            request = request.bearer_auth(auth_header);
        }
        request = apply_custom_headers(request, custom_headers)?;
        let response = request.send().await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        classify_status(response.status(), response.headers())?;
        let response = response.error_for_status()?;
        let content_type = content_type(response.headers());
        if !is_sse(content_type.as_deref()) && !is_json(content_type.as_deref()) {
            return Err(StreamableHttpError::UnexpectedContentType(content_type));
        }
        let max_size = max_sse_event_size.min(MAX_RPC_MESSAGE_BYTES);
        self.mark_stream_established();
        Ok(bounded_sse_stream(
            response.bytes_stream(),
            Arc::clone(&self.exceeded),
            max_size,
        ))
    }
}

pub(crate) fn classify_http_init(
    exceeded: bool,
    err: rmcp::service::ClientInitializeError,
) -> McpError {
    if exceeded {
        return McpError::CatalogLimit("RPC message exceeds 8 MiB before decode".into());
    }
    if err.is_authorization_required() {
        return McpError::AuthRequired("authentication required".into());
    }
    use rmcp::service::ClientInitializeError;
    let detail = match err {
        ClientInitializeError::Cancelled => return McpError::Cancelled,
        ClientInitializeError::JsonRpcError(error) => {
            format!("initialize RPC error {}", error.code.0)
        }
        ClientInitializeError::ExpectedInitResponse(_) => "invalid initialize response".into(),
        ClientInitializeError::ExpectedInitResult(_) => "invalid initialize result".into(),
        ClientInitializeError::ConflictInitResponseId(..)
        | ClientInitializeError::UncorrelatedErrorResponse { .. } => {
            "initialize response id mismatch".into()
        }
        ClientInitializeError::ConnectionClosed(_) => "connection closed during initialize".into(),
        ClientInitializeError::TransportError { .. } => "initialize transport error".into(),
        ClientInitializeError::NoCompatibleProtocolVersion { .. } => {
            "no compatible protocol version".into()
        }
        ClientInitializeError::NoPreferredProtocolVersion => "no preferred protocol version".into(),
        ClientInitializeError::LegacyFallbackFailed { .. } => {
            "initialize and legacy fallback failed".into()
        }
        _ => "MCP initialization failed".into(),
    };
    McpError::Transport(detail)
}

#[cfg(test)]
mod tests {
    use super::{EventByteLimiter, ThrottleState, BASE_DELAY, MAX_DELAY, STABLE_STREAM_THRESHOLD};
    use std::time::Duration;

    #[tokio::test]
    async fn rapid_sse_reconnects_use_exponential_backoff_capped_at_30s() {
        let mut state = ThrottleState::default();
        let start = tokio::time::Instant::now();
        state.mark_established(start);
        let now = start + Duration::from_millis(1);
        assert_eq!(
            state.plan_delay(now),
            None,
            "first rapid death reconnects immediately"
        );
        assert_eq!(
            state.plan_delay(now),
            Some(BASE_DELAY),
            "second consecutive rapid death waits 500ms"
        );
        assert_eq!(state.plan_delay(now), Some(Duration::from_secs(1)));
        assert_eq!(state.plan_delay(now), Some(Duration::from_secs(2)));
        for _ in 0..8 {
            let delay = state.plan_delay(now).expect("backoff continues");
            assert!(delay <= MAX_DELAY, "{delay:?}");
        }
        assert_eq!(state.plan_delay(now), Some(MAX_DELAY));
    }

    #[tokio::test]
    async fn stable_sse_streams_reset_backoff() {
        let mut state = ThrottleState::default();
        let start = tokio::time::Instant::now();
        state.mark_established(start);
        let rapid = start + Duration::from_millis(1);
        assert_eq!(state.plan_delay(rapid), None);
        assert_eq!(state.plan_delay(rapid), Some(BASE_DELAY));
        let stable = rapid + STABLE_STREAM_THRESHOLD + Duration::from_millis(1);
        state.mark_established(stable);
        let later = stable + STABLE_STREAM_THRESHOLD + Duration::from_millis(1);
        assert_eq!(state.plan_delay(later), None);
        assert_eq!(state.plan_delay(later), None);
    }

    #[test]
    fn lf_event_separators_reset_the_byte_count() {
        let mut limiter = EventByteLimiter::new(32);
        for _ in 0..8 {
            limiter
                .observe(b"data: hello\n\n")
                .expect("each LF-delimited event is under the cap");
        }
    }

    #[test]
    fn crlf_event_separators_reset_the_byte_count() {
        let mut limiter = EventByteLimiter::new(32);
        for _ in 0..8 {
            limiter
                .observe(b"data: hello\r\n\r\n")
                .expect("each CRLF-delimited event is under the cap");
        }
    }

    #[test]
    fn crlf_events_split_across_chunks_still_reset() {
        let mut limiter = EventByteLimiter::new(32);
        limiter.observe(b"data: hello\r\n").unwrap();
        limiter.observe(b"\r\n").unwrap();
        limiter.observe(b"data: hello\r").unwrap();
        limiter.observe(b"\n\r\n").unwrap();
        limiter
            .observe(b"data: hello\r\n\r\n")
            .expect("chunked CRLF events must not accumulate");
    }

    #[test]
    fn a_single_oversize_crlf_event_still_fails() {
        let mut limiter = EventByteLimiter::new(8);
        let mut event = b"data: ".to_vec();
        event.extend(std::iter::repeat_n(b'x', 16));
        event.extend_from_slice(b"\r\n\r\n");
        assert!(limiter.observe(&event).is_err());
    }

    #[test]
    fn cr_event_separators_reset_the_byte_count() {
        let mut limiter = EventByteLimiter::new(32);
        for _ in 0..8 {
            limiter
                .observe(b"data: hello\r\r")
                .expect("each CR-delimited event is under the cap");
        }
    }

    #[test]
    fn cr_events_split_across_chunks_still_reset() {
        let mut limiter = EventByteLimiter::new(32);
        limiter.observe(b"data: hello\r").unwrap();
        limiter.observe(b"\r").unwrap();
        limiter.observe(b"data: hello\r").unwrap();
        limiter
            .observe(b"\rdata: hello\r\r")
            .expect("chunked CR events must not accumulate");
    }
}
