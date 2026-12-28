use std::time::Duration;

use protocol::{ApiBackend, ConversationResponse, ProviderStateError, ToolCall};
use thiserror::Error;

use crate::retry::RetryReasonKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SamplingEvent {
    StreamStarted {
        request_id: String,
    },
    TextDelta {
        request_id: String,
        text: String,
    },
    ReasoningStarted {
        request_id: String,
    },
    ReasoningDelta {
        request_id: String,
        text: String,
    },
    ReasoningFinished {
        request_id: String,
        duration_ms: Option<u64>,
    },
    ToolCallDelta {
        request_id: String,
        tool_index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    ToolCallReady {
        request_id: String,
        tool_index: u32,
        call: ToolCall,
    },
    Retrying {
        request_id: String,
        attempt: u32,
        max_retries: u32,
        delay: Duration,
        reason: RetryReasonKind,
    },
    RetryAttemptStarted {
        request_id: String,
        attempt: u32,
    },
    Completed {
        request_id: String,
        response: ConversationResponse,
    },
    Error {
        request_id: String,
        error: SamplingError,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SamplingError {
    #[error("auth failed ({status}): {message}")]
    Auth { status: u16, message: String },
    #[error("api {status}: {message}")]
    Api {
        status: u16,
        message: String,
        error_code: Option<String>,
        should_retry: Option<bool>,
    },
    #[error("sampler config: {message}")]
    Config { message: String },
    #[error(transparent)]
    ProviderState(#[from] ProviderStateError),
    #[error("protocol error ({kind}): {bytes} bytes exceeds {limit}")]
    Protocol {
        kind: &'static str,
        bytes: usize,
        limit: usize,
    },
    #[error("model output was truncated by the token limit")]
    MaxTokensTruncation,
    #[error("model context window exceeded")]
    ContextWindowExceeded,
    /// Clamped output room is below the endpoint minimum. Compact first; if
    /// the room is still too small, surface this error instead of sending it.
    #[error(
        "output budget of {available} tokens is below the {} minimum of {minimum}",
        backend.as_str()
    )]
    OutputBudget {
        available: u32,
        minimum: u32,
        backend: ApiBackend,
    },
    /// Overflow detected in the full provider body before display truncation.
    /// Keep the original error's status and capped message intact.
    #[error(transparent)]
    ContextOverflow(Box<SamplingError>),
    /// In-band stream failure. `message` is the normalized provider text, so
    /// overflow detection can see it without an HTTP status.
    #[error("{message}")]
    Stream {
        message: String,
        error_code: Option<String>,
        should_retry: Option<bool>,
    },
    #[error("transport: {message}")]
    Transport { message: String },
    #[error("{message}")]
    Image { message: String },
    #[error("cancelled")]
    Cancelled,
    #[error("lagged")]
    Lagged,
    /// Shared content budget rejected a body. Not a client cancel.
    #[error("content budget exceeded: {bytes} bytes")]
    BudgetExceeded { bytes: usize },
    /// Provider refused the turn. Display text stays; model context must drop it.
    #[error("{message}")]
    ProviderRefusal { message: String },
}

impl SamplingError {
    pub fn from_provider_state(err: ProviderStateError) -> Self {
        match err {
            ProviderStateError::ItemTooLarge {
                kind, bytes, limit, ..
            } => Self::Protocol { kind, bytes, limit },
            ProviderStateError::ResponseTooLarge { bytes, limit } => Self::Protocol {
                kind: "provider_state",
                bytes,
                limit,
            },
            ProviderStateError::BudgetExceeded { bytes, .. } => Self::BudgetExceeded { bytes },
            other => Self::ProviderState(other),
        }
    }

    /// Whether another logical attempt can retry this failure without
    /// changing the request. Input overflow is handled separately by callers.
    pub fn is_retryable(&self) -> bool {
        use crate::retry::{classify_stream_payload, classify_with_retry_hint, RetryClass};
        let class = match self {
            Self::Transport { .. } => return true,
            Self::Api {
                status,
                message,
                error_code,
                should_retry,
            } => classify_with_retry_hint(
                *status,
                message,
                error_code.as_deref(),
                None,
                None,
                *should_retry,
            ),
            Self::Stream {
                message,
                error_code,
                should_retry,
            } if *should_retry != Some(false) => {
                classify_stream_payload(message, error_code.as_deref())
            }
            _ => return false,
        };
        matches!(
            class,
            RetryClass::RetryTransient | RetryClass::RetryRateLimit { .. }
        )
    }

    pub fn is_context_overflow_hint(&self) -> bool {
        match self {
            Self::ContextWindowExceeded | Self::ContextOverflow(_) | Self::OutputBudget { .. } => {
                true
            }
            Self::Api {
                message,
                error_code,
                ..
            }
            | Self::Stream {
                message,
                error_code,
                ..
            } => is_context_overflow_hint(message, error_code.as_deref()),
            _ => false,
        }
    }
}

pub(crate) fn is_context_overflow_code(code: &str) -> bool {
    matches!(
        code.to_ascii_lowercase().as_str(),
        "context_length_exceeded"
            | "context_window_exceeded"
            | "model_context_window_exceeded"
            | "exceed_context_size_error"
    )
}

pub(crate) fn is_context_overflow_hint(message: &str, error_code: Option<&str>) -> bool {
    let code_matches = error_code.is_some_and(|code| {
        is_context_overflow_code(code)
            || code.eq_ignore_ascii_case("prompt_too_long")
            || code.eq_ignore_ascii_case("request_too_large")
    });
    if code_matches {
        return true;
    }
    let message = message.to_ascii_lowercase();
    message.contains("too long for this model")
        || message.contains("prompt is too long")
        || message.contains("prompt too long")
        || message.contains("maximum prompt length")
        || message.contains("maximum context length")
        || message.contains("context_length_exceeded")
        || message.contains("context_window_exceeded")
        || message.contains("exceed_context_size_error")
        || message.contains("context window exceeded")
        || message.contains("context length exceeded")
        || message.contains("exceeds the context size")
        || message.contains("exceeds the context window")
        || message.contains("request_too_large")
        || message.contains("exceeds the available context size")
        || message.contains("range of input length should be")
        || (message.contains("current message") && message.contains("exceeds budget"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_context_errors_are_distinct_from_payload_and_rate_limits() {
        for code in ["exceed_context_size_error", "MODEL_CONTEXT_WINDOW_EXCEEDED"] {
            assert!(is_context_overflow_hint("too many tokens", Some(code)));
            assert!(is_context_overflow_hint(&format!("provider: {code}"), None));
        }
        for message in [
            "Context window exceeded",
            "Context length exceeded",
            "Input exceeds the context size",
        ] {
            assert!(is_context_overflow_hint(message, None), "{message}");
        }
        assert!(!is_context_overflow_hint(
            "too many tokens per minute",
            None
        ));
        assert!(!SamplingError::Api {
            status: 413,
            message: "payload too large".into(),
            error_code: None,
            should_retry: None,
        }
        .is_context_overflow_hint());
    }
}
