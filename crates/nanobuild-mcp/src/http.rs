use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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

#[derive(Clone)]
pub(crate) struct BoundedHttpClient {
    inner: reqwest::Client,
    exceeded: Arc<AtomicBool>,
}

impl BoundedHttpClient {
    fn new(inner: reqwest::Client, exceeded: Arc<AtomicBool>) -> Self {
        Self { inner, exceeded }
    }
}

pub(crate) fn http_transport(
    resolved: &ResolvedHttpConfig,
    exceeded: Arc<AtomicBool>,
) -> Result<StreamableHttpClientTransport<BoundedHttpClient>, McpError> {
    let connect_timeout = Duration::from_secs(resolved.startup_timeout_sec());
    let inner = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .build()
        .map_err(|err| McpError::Transport(err.to_string()))?;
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
    last_was_lf: bool,
}

impl EventByteLimiter {
    fn new(max: usize) -> Self {
        Self {
            max,
            current: 0,
            last_was_lf: false,
        }
    }

    fn observe(&mut self, chunk: &[u8]) -> Result<(), ()> {
        for &byte in chunk {
            if byte == b'\n' {
                if self.last_was_lf {
                    self.current = 0;
                } else {
                    self.current = self.current.saturating_add(1);
                    if self.current > self.max {
                        return Err(());
                    }
                }
                self.last_was_lf = true;
            } else {
                self.last_was_lf = false;
                self.current = self.current.saturating_add(1);
                if self.current > self.max {
                    return Err(());
                }
            }
        }
        Ok(())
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
            match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                Ok(message) => Ok(StreamableHttpPostResponse::Json(message, session_id)),
                Err(_) => Ok(StreamableHttpPostResponse::Accepted),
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
        return McpError::AuthRequired(
            err.auth_challenge()
                .filter(|value| !value.is_empty())
                .unwrap_or("authentication required")
                .to_string(),
        );
    }
    match err {
        rmcp::service::ClientInitializeError::Cancelled => McpError::Cancelled,
        other => McpError::Transport(other.to_string()),
    }
}
