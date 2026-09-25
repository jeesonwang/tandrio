use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use protocol::conversation::chat_completions::encode_chat_completions_with_options;
use protocol::conversation::messages::encode_messages_with_options;
use protocol::conversation::responses::encode_responses_with_options;
use protocol::{ApiBackend, ConversationRequest, ConversationResponse, ProviderScope, StopReason};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::budget::{effective_max_completion_tokens, RequestTokenEstimate};
use crate::client::{apply_auth, apply_headers, endpoint_url};
use crate::config::SamplerConfig;
use crate::events::{SamplingError, SamplingEvent};
use crate::handle::{lock_runtime, spawn_model_discovery, SamplerCommand, SamplerRuntimeConfig};
use crate::provider_error::normalize_provider_error;
use crate::retry::{backoff_ms, classify_with_retry_hint, to_error, RetryClass, MAX_RETRIES};
use crate::stream::chat_completions::{push_sse_line, ChatCompletionsAccumulator};
use crate::stream::messages::MessagesAccumulator;
use crate::stream::responses::ResponsesAccumulator;
use crate::stream::{Delta, ParsedSseEvent, SseParseError, SseParser, StreamKind};

pub async fn run(
    mut cmd_rx: mpsc::UnboundedReceiver<SamplerCommand>,
    cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    event_tx: broadcast::Sender<SamplingEvent>,
    runtime: Arc<Mutex<SamplerRuntimeConfig>>,
    client: reqwest::Client,
) {
    let mut config = None;
    let mut pending_requests = VecDeque::new();
    // Queued until DiscoveryFinished so startup discovery cannot revert a user switch.
    let mut pending_model_update = None;
    let mut tokens: HashMap<String, CancellationToken> = HashMap::new();
    let mut pending_cancels: HashSet<String> = HashSet::new();

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            SamplerCommand::Submit {
                request_id,
                request,
                token_estimate,
            } => {
                if let Some(config) = config.as_ref() {
                    spawn_request(
                        config,
                        &client,
                        request_id,
                        request,
                        token_estimate,
                        &mut tokens,
                        &mut pending_cancels,
                        &cmd_tx,
                        &event_tx,
                    );
                } else if pending_cancels.remove(&request_id) {
                    emit_cancelled(&event_tx, request_id);
                } else {
                    pending_requests.push_back((request_id, request, token_estimate));
                }
            }
            SamplerCommand::Cancel { request_id } => {
                if let Some(token) = tokens.get(&request_id) {
                    token.cancel();
                } else if let Some(index) = pending_requests
                    .iter()
                    .position(|(pending_id, ..)| pending_id == &request_id)
                {
                    pending_requests.remove(index);
                    emit_cancelled(&event_tx, request_id);
                } else {
                    pending_cancels.insert(request_id);
                }
            }
            SamplerCommand::RequestFinished { request_id } => {
                tokens.remove(&request_id);
                pending_cancels.remove(&request_id);
            }
            SamplerCommand::UpdateModel {
                model,
                context_window,
                max_completion_tokens,
            } => {
                let update = ModelUpdate {
                    model,
                    context_window,
                    max_completion_tokens,
                };
                match config.as_mut() {
                    Some(current) => {
                        apply_model_update(current, &update);
                        sync_runtime(&runtime, current);
                        maybe_spawn_rediscovery(current, &update, &client, &cmd_tx);
                    }
                    None => pending_model_update = Some(update),
                }
            }
            SamplerCommand::DiscoveryFinished { config: discovered } => {
                if let Some(current) = config.as_mut() {
                    if merge_discovered_windows(current, &discovered) {
                        sync_runtime(&runtime, current);
                    }
                    continue;
                }
                let mut discovered = discovered;
                let pending = pending_model_update.take();
                if let Some(update) = pending.as_ref() {
                    apply_model_update(&mut discovered, update);
                }
                sync_runtime(&runtime, &discovered);
                while let Some((request_id, request, token_estimate)) = pending_requests.pop_front()
                {
                    spawn_request(
                        &discovered,
                        &client,
                        request_id,
                        request,
                        token_estimate,
                        &mut tokens,
                        &mut pending_cancels,
                        &cmd_tx,
                        &event_tx,
                    );
                }
                config = Some(discovered);
                if let (Some(update), Some(current)) = (pending.as_ref(), config.as_ref()) {
                    maybe_spawn_rediscovery(current, update, &client, &cmd_tx);
                }
            }
        }
    }
}

struct ModelUpdate {
    model: String,
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
}

fn apply_model_update(config: &mut SamplerConfig, update: &ModelUpdate) {
    config.model = update.model.clone();
    config.provider_scope.model = update.model.clone();
    if let Some(context_window) = update.context_window {
        config.context_window = context_window;
        config.context_window_overridden = true;
    }
    if let Some(max_completion_tokens) = update.max_completion_tokens {
        config.max_completion_tokens = max_completion_tokens;
        config.max_completion_tokens_overridden = true;
    }
}

fn sync_runtime(runtime: &Mutex<SamplerRuntimeConfig>, config: &SamplerConfig) {
    let mut runtime = lock_runtime(runtime);
    runtime.context_window = config.context_window;
    runtime.max_completion_tokens = config.max_completion_tokens;
}

fn merge_discovered_windows(current: &mut SamplerConfig, discovered: &SamplerConfig) -> bool {
    if current.model != discovered.model {
        return false;
    }
    if !current.context_window_overridden {
        current.context_window = discovered.context_window;
    }
    if !current.max_completion_tokens_overridden {
        current.max_completion_tokens = discovered.max_completion_tokens;
    }
    true
}

fn maybe_spawn_rediscovery(
    config: &SamplerConfig,
    update: &ModelUpdate,
    client: &reqwest::Client,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
) {
    if update.context_window.is_some() || update.max_completion_tokens.is_some() {
        return;
    }
    if !config.model_discovery {
        return;
    }
    if config.context_window_overridden && config.max_completion_tokens_overridden {
        return;
    }
    spawn_model_discovery(config.clone(), client.clone(), cmd_tx.clone());
}

fn emit_cancelled(event_tx: &broadcast::Sender<SamplingEvent>, request_id: String) {
    let _ = event_tx.send(SamplingEvent::Error {
        request_id,
        error: SamplingError::Cancelled,
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_request(
    config: &SamplerConfig,
    client: &reqwest::Client,
    request_id: String,
    request: ConversationRequest,
    token_estimate: RequestTokenEstimate,
    tokens: &mut HashMap<String, CancellationToken>,
    pending_cancels: &mut HashSet<String>,
    cmd_tx: &mpsc::UnboundedSender<SamplerCommand>,
    event_tx: &broadcast::Sender<SamplingEvent>,
) {
    let cancel = CancellationToken::new();
    if pending_cancels.remove(&request_id) {
        cancel.cancel();
    }
    tokens.insert(request_id.clone(), cancel.clone());
    let mut config = config.clone();
    config.max_completion_tokens = effective_max_completion_tokens(
        token_estimate,
        config.context_window,
        config.max_completion_tokens,
    );
    let client = client.clone();
    let event_tx = event_tx.clone();
    let cmd_tx = cmd_tx.clone();
    let finished_id = request_id.clone();
    tokio::spawn(async move {
        run_request(config, client, request_id, request, cancel, event_tx).await;
        let _ = cmd_tx.send(SamplerCommand::RequestFinished {
            request_id: finished_id,
        });
    });
}

struct Terminal {
    request_id: String,
    event_tx: broadcast::Sender<SamplingEvent>,
    sent: bool,
}

impl Terminal {
    fn complete(&mut self, response: ConversationResponse) {
        if self.sent {
            return;
        }
        self.sent = true;
        let _ = self.event_tx.send(SamplingEvent::Completed {
            request_id: self.request_id.clone(),
            response,
        });
    }

    fn error(&mut self, error: SamplingError) {
        if self.sent {
            return;
        }
        self.sent = true;
        let _ = self.event_tx.send(SamplingEvent::Error {
            request_id: self.request_id.clone(),
            error,
        });
    }
}

enum AttemptOutcome {
    Success(ConversationResponse),
    Retry {
        reason: String,
        retry_after_ms: Option<u64>,
        final_error: SamplingError,
    },
    Fatal(SamplingError),
    Cancelled,
}

enum StreamSession {
    Chat(Box<ChatCompletionsAccumulator>),
    Responses(Box<ResponsesAccumulator>),
    Messages(Box<MessagesAccumulator>),
}

impl StreamSession {
    fn new(kind: StreamKind, scope: ProviderScope) -> Self {
        match kind {
            StreamKind::ChatCompletions => {
                Self::Chat(Box::new(ChatCompletionsAccumulator::new(scope)))
            }
            StreamKind::Responses => Self::Responses(Box::new(ResponsesAccumulator::new(scope))),
            StreamKind::Messages => Self::Messages(Box::new(MessagesAccumulator::new(scope))),
        }
    }

    fn apply(&mut self, ev: &ParsedSseEvent) -> Result<Vec<Delta>, SamplingError> {
        match self {
            Self::Chat(acc) => push_sse_line(acc, &format!("data: {}", ev.raw_data)),
            Self::Responses(acc) => acc
                .apply(&ev.event, &parse_sse_data(&ev.raw_data)?, &ev.raw_data)
                .map_err(SamplingError::from_provider_state),
            Self::Messages(acc) => acc
                .apply(&ev.event, &parse_sse_data(&ev.raw_data)?)
                .map_err(SamplingError::from_provider_state),
        }
    }

    fn is_finished(&self) -> bool {
        match self {
            Self::Chat(acc) => acc.saw_done,
            Self::Responses(acc) => acc.completed,
            Self::Messages(acc) => acc.stopped,
        }
    }

    fn saw_output(&self) -> bool {
        match self {
            Self::Chat(acc) => acc.saw_output,
            Self::Responses(acc) => acc.saw_output,
            Self::Messages(acc) => acc.saw_output,
        }
    }

    fn into_response(self) -> Result<ConversationResponse, SamplingError> {
        let mut response = match self {
            Self::Chat(acc) => acc.into_response(),
            Self::Responses(acc) => acc.into_response(),
            Self::Messages(acc) => acc.into_response(),
        }
        .map_err(SamplingError::from_provider_state)?;
        if !response.tool_calls().is_empty() {
            response.stop_reason = Some(StopReason::ToolCalls);
        }
        Ok(response)
    }

    fn incomplete_message(&self) -> &'static str {
        match self {
            Self::Chat(_) => "stream ended without [DONE]",
            Self::Responses(_) => "stream ended without response.completed",
            Self::Messages(_) => "stream ended without message_stop",
        }
    }
}

fn parse_sse_data(data: &str) -> Result<serde_json::Value, SamplingError> {
    if data.trim().is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_str(data).map_err(|e| SamplingError::Transport {
        message: e.to_string(),
    })
}

fn encode_body(
    backend: ApiBackend,
    request: &ConversationRequest,
    max_completion_tokens: u32,
    include_stream_options: bool,
) -> Result<serde_json::Value, SamplingError> {
    let prepared = crate::image_prepare::prepare_images(request)
        .map_err(|message| SamplingError::Image { message })?;
    encode_prepared_body(
        backend,
        &prepared,
        max_completion_tokens,
        include_stream_options,
    )
}

/// `fit_image` can take seconds for a screenshot. Run it on the blocking pool
/// so one worker is not stuck, and let cancel win without waiting for it.
async fn encode_body_off_runtime(
    cancel: &CancellationToken,
    backend: ApiBackend,
    request: ConversationRequest,
    max_completion_tokens: u32,
    include_stream_options: bool,
) -> Result<serde_json::Value, AttemptOutcome> {
    select_blocking(cancel, move || {
        encode_body(
            backend,
            &request,
            max_completion_tokens,
            include_stream_options,
        )
    })
    .await
}

async fn select_blocking<T, F>(cancel: &CancellationToken, work: F) -> Result<T, AttemptOutcome>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, SamplingError> + Send + 'static,
{
    let task = tokio::task::spawn_blocking(work);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AttemptOutcome::Cancelled),
        joined = task => match joined {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(AttemptOutcome::Fatal(error)),
            Err(_) => Err(AttemptOutcome::Fatal(SamplingError::Transport {
                message: "image prepare failed".into(),
            })),
        },
    }
}

pub(crate) fn encode_prepared_body(
    backend: ApiBackend,
    prepared: &ConversationRequest,
    max_completion_tokens: u32,
    include_stream_options: bool,
) -> Result<serde_json::Value, SamplingError> {
    let body = match backend {
        ApiBackend::ChatCompletions => encode_chat_completions_with_options(
            prepared,
            Some(max_completion_tokens),
            include_stream_options,
        ),
        ApiBackend::Responses => {
            encode_responses_with_options(prepared, Some(max_completion_tokens))
        }
        ApiBackend::Messages => encode_messages_with_options(prepared, Some(max_completion_tokens)),
    }
    .map_err(SamplingError::from)?;
    if crate::image_prepare::request_has_images(prepared) {
        crate::image_prepare::reject_encoded_body(&body)
            .map_err(|message| SamplingError::Image { message })?;
    }
    Ok(body)
}

fn header_bool(headers: &reqwest::header::HeaderMap, name: &str) -> Option<bool> {
    let value = headers.get(name)?.to_str().ok()?;
    if value.eq_ignore_ascii_case("true") {
        Some(true)
    } else if value.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

async fn run_request(
    config: SamplerConfig,
    client: reqwest::Client,
    request_id: String,
    mut request: ConversationRequest,
    cancel: CancellationToken,
    event_tx: broadcast::Sender<SamplingEvent>,
) {
    if request.provider_scope.provider_id.trim().is_empty() {
        request.provider_scope = config.provider_scope.clone();
        request.model = config.provider_scope.model.clone();
    } else if request.model.is_empty() {
        request.model = request.provider_scope.model.clone();
    }
    tracing::debug!(
        request_id = %request_id,
        model = %config.model,
        backend = config.api_backend.as_str(),
        "sample start"
    );

    let mut terminal = Terminal {
        request_id: request_id.clone(),
        event_tx: event_tx.clone(),
        sent: false,
    };

    if cancel.is_cancelled() {
        terminal.error(SamplingError::Cancelled);
        return;
    }

    for attempt in 0..=MAX_RETRIES {
        match do_attempt(&config, &client, &request_id, &request, &cancel, &event_tx).await {
            AttemptOutcome::Success(response) => {
                terminal.complete(response);
                return;
            }
            AttemptOutcome::Cancelled => {
                terminal.error(SamplingError::Cancelled);
                return;
            }
            AttemptOutcome::Fatal(error) => {
                terminal.error(error);
                return;
            }
            AttemptOutcome::Retry {
                reason,
                retry_after_ms,
                final_error,
            } => {
                if attempt == MAX_RETRIES {
                    terminal.error(final_error);
                    return;
                }
                let _ = event_tx.send(SamplingEvent::Retrying {
                    request_id: request_id.clone(),
                    attempt: attempt + 1,
                    reason,
                });
                let delay = Duration::from_millis(backoff_ms(attempt, retry_after_ms));
                tokio::select! {
                    _ = cancel.cancelled() => {
                        terminal.error(SamplingError::Cancelled);
                        return;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

async fn do_attempt(
    config: &SamplerConfig,
    client: &reqwest::Client,
    request_id: &str,
    request: &ConversationRequest,
    cancel: &CancellationToken,
    event_tx: &broadcast::Sender<SamplingEvent>,
) -> AttemptOutcome {
    let url = match endpoint_url(
        &config.base_url,
        config.api_backend.path(),
        &config.query_params,
    ) {
        Ok(url) => url,
        Err(message) => return AttemptOutcome::Fatal(SamplingError::Config { message }),
    };
    let body = if crate::image_prepare::request_has_images(request) {
        match encode_body_off_runtime(
            cancel,
            config.api_backend,
            request.clone(),
            config.max_completion_tokens,
            config.include_stream_options,
        )
        .await
        {
            Ok(body) => body,
            Err(outcome) => return outcome,
        }
    } else {
        match encode_body(
            config.api_backend,
            request,
            config.max_completion_tokens,
            config.include_stream_options,
        ) {
            Ok(body) => body,
            Err(error) => return AttemptOutcome::Fatal(error),
        }
    };
    let builder = client.post(&url).json(&body);
    let builder = match apply_auth(builder, config.auth_scheme, config.api_key.as_deref()) {
        Ok(builder) => builder,
        Err(message) => return AttemptOutcome::Fatal(SamplingError::Config { message }),
    };
    let builder = match apply_headers(builder, &config.headers) {
        Ok(builder) => builder,
        Err(message) => return AttemptOutcome::Fatal(SamplingError::Config { message }),
    };

    let response = tokio::select! {
        _ = cancel.cancelled() => return AttemptOutcome::Cancelled,
        res = builder.send() => match res {
            Ok(r) => r,
            Err(e) => {
                let message = e.to_string();
                return AttemptOutcome::Retry {
                    reason: message.clone(),
                    retry_after_ms: None,
                    final_error: SamplingError::Transport { message },
                };
            }
        },
    };

    let status = response.status().as_u16();
    if status != 200 {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let should_retry = header_bool(response.headers(), "x-should-retry");
        let body = tokio::select! {
            _ = cancel.cancelled() => return AttemptOutcome::Cancelled,
            text = response.text() => text.unwrap_or_default(),
        };
        let normalized = normalize_provider_error(&body);
        let error_code = normalized.code;
        let hint_message = match normalized.message {
            Some(message) => format!("{message}\n{body}"),
            None => body.clone(),
        };
        let class = classify_with_retry_hint(
            status,
            &hint_message,
            error_code.as_deref(),
            retry_after.as_deref(),
            should_retry,
        );
        let error = || to_error(class, status, &body, error_code.clone(), should_retry);
        return match class {
            RetryClass::FatalAuth | RetryClass::FatalHttp => AttemptOutcome::Fatal(error()),
            RetryClass::RetryRateLimit { retry_after_ms } => AttemptOutcome::Retry {
                reason: format!("http {status}"),
                retry_after_ms: Some(retry_after_ms),
                final_error: error(),
            },
            RetryClass::RetryTransient => AttemptOutcome::Retry {
                reason: format!("http {status}"),
                retry_after_ms: None,
                final_error: error(),
            },
        };
    }

    let _ = event_tx.send(SamplingEvent::StreamStarted {
        request_id: request_id.to_string(),
    });
    let mut session = StreamSession::new(
        StreamKind::from_backend(config.api_backend),
        config.provider_scope.clone(),
    );
    let mut parser = SseParser::default();
    let mut stream = response.bytes_stream();

    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return AttemptOutcome::Cancelled,
            next = stream.next() => next,
        };
        match chunk {
            None => break,
            Some(Err(e)) => {
                let message = e.to_string();
                if session.saw_output() {
                    return AttemptOutcome::Fatal(SamplingError::Transport { message });
                }
                return AttemptOutcome::Retry {
                    reason: message.clone(),
                    retry_after_ms: None,
                    final_error: SamplingError::Transport { message },
                };
            }
            Some(Ok(bytes)) => {
                if let Err(error) =
                    drain_sse(&mut parser, &mut session, &bytes, request_id, event_tx)
                {
                    return AttemptOutcome::Fatal(error);
                }
                if session.is_finished() {
                    return finish_session(session);
                }
            }
        }
    }

    match parser.finish() {
        Ok(Some(ev)) => {
            if let Err(error) = apply_sse(&mut session, &ev, request_id, event_tx) {
                return AttemptOutcome::Fatal(error);
            }
        }
        Ok(None) => {}
        Err(error) => return AttemptOutcome::Fatal(map_sse_error(error)),
    }

    if session.is_finished() {
        return finish_session(session);
    }
    let message = session.incomplete_message().to_string();
    if session.saw_output() {
        AttemptOutcome::Fatal(SamplingError::Transport { message })
    } else {
        AttemptOutcome::Retry {
            reason: message.clone(),
            retry_after_ms: None,
            final_error: SamplingError::Transport { message },
        }
    }
}

fn finish_session(session: StreamSession) -> AttemptOutcome {
    let response = match session.into_response() {
        Ok(response) => response,
        Err(error) => {
            if let SamplingError::Protocol { kind, bytes, limit } = &error {
                tracing::warn!(kind, bytes, limit, "protocol limit exceeded");
            }
            return AttemptOutcome::Fatal(error);
        }
    };
    match response.stop_reason {
        Some(StopReason::MaxTokens) => {
            return AttemptOutcome::Fatal(SamplingError::MaxTokensTruncation);
        }
        Some(StopReason::ModelContextWindowExceeded) => {
            return AttemptOutcome::Fatal(SamplingError::ContextWindowExceeded);
        }
        _ => {}
    }
    AttemptOutcome::Success(response)
}

fn map_sse_error(error: SseParseError) -> SamplingError {
    match error {
        SseParseError::EventTooLarge { bytes, limit } => {
            tracing::warn!(bytes, limit, "sse event too large");
            SamplingError::Protocol {
                kind: "sse_event",
                bytes,
                limit,
            }
        }
    }
}

fn drain_sse(
    parser: &mut SseParser,
    session: &mut StreamSession,
    bytes: &[u8],
    request_id: &str,
    event_tx: &broadcast::Sender<SamplingEvent>,
) -> Result<(), SamplingError> {
    for ev in parser.push(bytes).map_err(map_sse_error)? {
        apply_sse(session, &ev, request_id, event_tx)?;
        if session.is_finished() {
            break;
        }
    }
    Ok(())
}

fn apply_sse(
    session: &mut StreamSession,
    ev: &ParsedSseEvent,
    request_id: &str,
    event_tx: &broadcast::Sender<SamplingEvent>,
) -> Result<(), SamplingError> {
    let deltas = session.apply(ev)?;
    for delta in deltas {
        match delta {
            Delta::Text(text) => {
                let _ = event_tx.send(SamplingEvent::TextDelta {
                    request_id: request_id.to_string(),
                    text,
                });
            }
            Delta::Thinking(text) => {
                let _ = event_tx.send(SamplingEvent::ReasoningDelta {
                    request_id: request_id.to_string(),
                    text,
                });
            }
            Delta::Tool {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let _ = event_tx.send(SamplingEvent::ToolCallDelta {
                    request_id: request_id.to_string(),
                    tool_index: index,
                    id,
                    name,
                    arguments_delta,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tokio_util::sync::CancellationToken;

    use super::{select_blocking, AttemptOutcome};
    use crate::SamplingError;

    #[tokio::test]
    async fn cancelling_during_image_prepare_does_not_wait_for_it() {
        let cancel = CancellationToken::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let started = Arc::new(AtomicBool::new(false));
        let started_flag = Arc::clone(&started);
        let cancel_for_task = cancel.clone();
        let task = tokio::spawn(async move {
            select_blocking(&cancel_for_task, move || {
                started_flag.store(true, Ordering::SeqCst);
                let _ = release_rx.recv();
                let _ = done_tx.send(());
                Ok::<(), SamplingError>(())
            })
            .await
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                let _ = release_tx.send(());
                panic!("blocking prepare did not start");
            }
            tokio::task::yield_now().await;
        }

        struct Release(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let release = Release(Some(release_tx));

        cancel.cancel();
        let started_at = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("cancel must not wait for image prepare")
            .expect("task");
        assert!(started_at.elapsed() < Duration::from_millis(500));
        assert!(matches!(outcome, Err(AttemptOutcome::Cancelled)));
        drop(release);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocking prepare must finish after release");
    }
}
