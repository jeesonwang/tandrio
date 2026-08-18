use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures::StreamExt;
use nanobuild_types::conversation::encode_chat_completions;
use nanobuild_types::{ApiBackend, ConversationRequest, ConversationResponse};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::client::{apply_auth, join_url};
use crate::config::SamplerConfig;
use crate::events::{SamplingError, SamplingEvent};
use crate::handle::SamplerCommand;
use crate::retry::{backoff_ms, classify, to_error, RetryClass, MAX_RETRIES};
use crate::stream::chat_completions::{push_sse_line, ChatCompletionsAccumulator, Delta};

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
            } => {
                let cancel = CancellationToken::new();
                if pending_cancels.remove(&request_id) {
                    cancel.cancel();
                }
                tokens.insert(request_id.clone(), cancel.clone());
                let config = config.clone();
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
    if config.api_backend != ApiBackend::ChatCompletions {
        return AttemptOutcome::Fatal(SamplingError::Transport {
            message: format!("unsupported api backend: {}", config.api_backend.as_str()),
        });
    }

    let url = join_url(&config.base_url, config.api_backend.path());
    let body = encode_chat_completions(request);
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
    if status != 200 {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = tokio::select! {
            _ = cancel.cancelled() => return AttemptOutcome::Cancelled,
            text = response.text() => text.unwrap_or_default(),
        };
        let class = classify(status, &body, retry_after.as_deref());
        return match class {
            RetryClass::FatalAuth | RetryClass::FatalContext | RetryClass::FatalHttp => {
                AttemptOutcome::Fatal(to_error(class, status, &body))
            }
            RetryClass::RetryRateLimit { retry_after_ms } => AttemptOutcome::Retry {
                reason: format!("http {status}"),
                retry_after_ms: Some(retry_after_ms),
                final_error: to_error(class, status, &body),
            },
            RetryClass::RetryTransient => AttemptOutcome::Retry {
                reason: format!("http {status}"),
                retry_after_ms: None,
                final_error: to_error(class, status, &body),
            },
        };
    }

    let _ = event_tx.send(SamplingEvent::StreamStarted {
        request_id: request_id.to_string(),
    });

    let mut acc = ChatCompletionsAccumulator::default();
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();

    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return AttemptOutcome::Cancelled,
            next = stream.next() => next,
        };
        match chunk {
            None => break,
            Some(Err(e)) => {
                let message = e.to_string();
                if acc.saw_output {
                    return AttemptOutcome::Fatal(SamplingError::Transport { message });
                }
                return AttemptOutcome::Retry {
                    reason: message.clone(),
                    retry_after_ms: None,
                    final_error: SamplingError::Transport { message },
                };
            }
            Some(Ok(bytes)) => {
                buf.extend_from_slice(&bytes);
                if let Err(error) = drain_lines(&mut buf, &mut acc, request_id, event_tx) {
                    return AttemptOutcome::Fatal(error);
                }
                if acc.saw_done {
                    return AttemptOutcome::Success(acc.into_response());
                }
            }
        }
    }

    if !buf.is_empty() {
        if let Err(error) = apply_line(&mut acc, &buf, request_id, event_tx) {
            return AttemptOutcome::Fatal(error);
        }
    }

    if acc.saw_done {
        return AttemptOutcome::Success(acc.into_response());
    }
    let message = "stream ended without [DONE]".to_string();
    if acc.saw_output {
        AttemptOutcome::Fatal(SamplingError::Transport { message })
    } else {
        AttemptOutcome::Retry {
            reason: message.clone(),
            retry_after_ms: None,
            final_error: SamplingError::Transport { message },
        }
    }
}

fn drain_lines(
    buf: &mut Vec<u8>,
    acc: &mut ChatCompletionsAccumulator,
    request_id: &str,
    event_tx: &broadcast::Sender<SamplingEvent>,
) -> Result<(), SamplingError> {
    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = buf.drain(..=pos).collect();
        apply_line(acc, &line, request_id, event_tx)?;
        if acc.saw_done {
            break;
        }
    }
    Ok(())
}

fn apply_line(
    acc: &mut ChatCompletionsAccumulator,
    line: &[u8],
    request_id: &str,
    event_tx: &broadcast::Sender<SamplingEvent>,
) -> Result<(), SamplingError> {
    let line = String::from_utf8_lossy(line);
    let deltas = push_sse_line(acc, &line)?;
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
