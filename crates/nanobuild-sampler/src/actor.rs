use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures::StreamExt;
use nanobuild_types::conversation::chat_completions::encode_chat_completions_with_options;
use nanobuild_types::conversation::messages::encode_messages_with_options;
use nanobuild_types::conversation::responses::encode_responses_with_options;
use nanobuild_types::{
    ApiBackend, ConversationRequest, ConversationResponse, ResponseModelMetadata, StopReason,
};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::client::{apply_auth, join_url};
use crate::config::SamplerConfig;
use crate::events::{SamplingError, SamplingEvent};
use crate::handle::SamplerCommand;
use crate::retry::{backoff_ms, classify_with_retry_hint, to_error, RetryClass, MAX_RETRIES};
use crate::stream::chat_completions::{push_sse_line, ChatCompletionsAccumulator};
use crate::stream::messages::MessagesAccumulator;
use crate::stream::responses::ResponsesAccumulator;
use crate::stream::{Delta, SseEvent, SseParser, StreamKind};

pub async fn run(
    config: SamplerConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<SamplerCommand>,
    cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    event_tx: broadcast::Sender<SamplingEvent>,
) {
    let client = reqwest::Client::new();
    let mut tokens: HashMap<String, CancellationToken> = HashMap::new();
    let mut pending_cancels: HashSet<String> = HashSet::new();

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            SamplerCommand::Submit {
                request_id,
                request,
                max_completion_tokens,
            } => {
                let cancel = CancellationToken::new();
                if pending_cancels.remove(&request_id) {
                    cancel.cancel();
                }
                tokens.insert(request_id.clone(), cancel.clone());
                let mut config = config.clone();
                config.max_completion_tokens = max_completion_tokens;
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
            SamplerCommand::Cancel { request_id } => {
                if let Some(token) = tokens.get(&request_id) {
                    token.cancel();
                } else {
                    pending_cancels.insert(request_id);
                }
            }
            SamplerCommand::RequestFinished { request_id } => {
                tokens.remove(&request_id);
                pending_cancels.remove(&request_id);
            }
        }
    }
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
    Chat(ChatCompletionsAccumulator),
    Responses(ResponsesAccumulator),
    Messages(MessagesAccumulator),
}

impl StreamSession {
    fn new(kind: StreamKind) -> Self {
        match kind {
            StreamKind::ChatCompletions => Self::Chat(ChatCompletionsAccumulator::default()),
            StreamKind::Responses => Self::Responses(ResponsesAccumulator::default()),
            StreamKind::Messages => Self::Messages(MessagesAccumulator::default()),
        }
    }

    fn apply(&mut self, ev: &SseEvent) -> Result<Vec<Delta>, SamplingError> {
        match self {
            Self::Chat(acc) => push_sse_line(acc, &format!("data: {}", ev.data)),
            Self::Responses(acc) => Ok(acc.apply(&ev.event, &parse_sse_data(&ev.data)?)),
            Self::Messages(acc) => Ok(acc.apply(&ev.event, &parse_sse_data(&ev.data)?)),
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

    fn into_response(self, model_metadata: Option<ResponseModelMetadata>) -> ConversationResponse {
        let mut response = match self {
            Self::Chat(acc) => acc.into_response(),
            Self::Responses(acc) => acc.into_response(),
            Self::Messages(acc) => acc.into_response(),
        };
        if !response.tool_calls.is_empty() {
            response.stop_reason = Some(StopReason::ToolCalls);
        }
        response.model_metadata = model_metadata;
        response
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
) -> serde_json::Value {
    match backend {
        ApiBackend::ChatCompletions => {
            encode_chat_completions_with_options(request, Some(max_completion_tokens))
        }
        ApiBackend::Responses => {
            encode_responses_with_options(request, Some(max_completion_tokens))
        }
        ApiBackend::Messages => encode_messages_with_options(request, Some(max_completion_tokens)),
    }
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

fn extract_model_metadata(headers: &reqwest::header::HeaderMap) -> Option<ResponseModelMetadata> {
    let context_window = headers
        .get("x-grok-context-window")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let max_completion_tokens = headers
        .get("x-grok-max-completion-tokens")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u32>().ok());
    if context_window.is_some() || max_completion_tokens.is_some() {
        Some(ResponseModelMetadata {
            context_window,
            max_completion_tokens,
        })
    } else {
        None
    }
}

fn parse_error_code(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .pointer("/error/code")
        .or_else(|| value.pointer("/error/type"))
        .or_else(|| value.get("code"))
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

async fn run_request(
    config: SamplerConfig,
    client: reqwest::Client,
    request_id: String,
    mut request: ConversationRequest,
    cancel: CancellationToken,
    event_tx: broadcast::Sender<SamplingEvent>,
) {
    if request.model.is_empty() {
        request.model = config.model.clone();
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
    let url = join_url(&config.base_url, config.api_backend.path());
    let body = encode_body(config.api_backend, request, config.max_completion_tokens);
    let builder = apply_auth(
        client.post(&url).json(&body),
        config.auth_scheme,
        &config.api_key,
    );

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
    let model_metadata = extract_model_metadata(response.headers());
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
        let error_code = parse_error_code(&body);
        let class = classify_with_retry_hint(
            status,
            &body,
            error_code.as_deref(),
            retry_after.as_deref(),
            should_retry,
        );
        let error = || {
            to_error(
                class,
                status,
                &body,
                error_code.clone(),
                should_retry,
                model_metadata.clone(),
            )
        };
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
    if let Some(metadata) = model_metadata.clone() {
        let _ = event_tx.send(SamplingEvent::ModelMetadata {
            request_id: request_id.to_string(),
            metadata,
        });
    }

    let mut session = StreamSession::new(StreamKind::from_backend(config.api_backend));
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
                    let response = session.into_response(model_metadata.clone());
                    if matches!(
                        response.stop_reason,
                        Some(StopReason::MaxTokens | StopReason::ModelContextWindowExceeded)
                    ) {
                        return AttemptOutcome::Fatal(SamplingError::MaxTokensTruncation);
                    }
                    return AttemptOutcome::Success(response);
                }
            }
        }
    }

    if let Some(ev) = parser.finish() {
        if let Err(error) = apply_sse(&mut session, &ev, request_id, event_tx) {
            return AttemptOutcome::Fatal(error);
        }
    }

    if session.is_finished() {
        let response = session.into_response(model_metadata);
        if matches!(
            response.stop_reason,
            Some(StopReason::MaxTokens | StopReason::ModelContextWindowExceeded)
        ) {
            return AttemptOutcome::Fatal(SamplingError::MaxTokensTruncation);
        }
        return AttemptOutcome::Success(response);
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

fn drain_sse(
    parser: &mut SseParser,
    session: &mut StreamSession,
    bytes: &[u8],
    request_id: &str,
    event_tx: &broadcast::Sender<SamplingEvent>,
) -> Result<(), SamplingError> {
    for ev in parser.push(bytes) {
        apply_sse(session, &ev, request_id, event_tx)?;
        if session.is_finished() {
            break;
        }
    }
    Ok(())
}

fn apply_sse(
    session: &mut StreamSession,
    ev: &SseEvent,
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
