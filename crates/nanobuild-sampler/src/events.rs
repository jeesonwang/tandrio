use nanobuild_types::{ConversationResponse, ResponseModelMetadata};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SamplingEvent {
    StreamStarted {
        request_id: String,
    },
    ModelMetadata {
        request_id: String,
        metadata: ResponseModelMetadata,
    },
    TextDelta {
        request_id: String,
        text: String,
    },
    ReasoningDelta {
        request_id: String,
        text: String,
    },
    ToolCallDelta {
        request_id: String,
        tool_index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    Retrying {
        request_id: String,
        attempt: u32,
        reason: String,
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
        model_metadata: Option<ResponseModelMetadata>,
    },
    #[error("model output was truncated by the token limit")]
    MaxTokensTruncation,
    #[error("transport: {message}")]
    Transport { message: String },
    #[error("cancelled")]
    Cancelled,
    #[error("lagged")]
    Lagged,
}

impl SamplingError {
    pub fn is_context_overflow_hint(&self) -> bool {
        let Self::Api {
            message,
            error_code,
            ..
        } = self
        else {
            return false;
        };
        is_context_overflow_hint(message, error_code.as_deref())
    }

    pub fn model_metadata(&self) -> Option<&ResponseModelMetadata> {
        match self {
            Self::Api { model_metadata, .. } => model_metadata.as_ref(),
            _ => None,
        }
    }
}

pub(crate) fn is_context_overflow_hint(message: &str, error_code: Option<&str>) -> bool {
    let code_matches = error_code.is_some_and(|code| {
        matches!(
            code.to_ascii_lowercase().as_str(),
            "context_length_exceeded" | "context_window_exceeded" | "prompt_too_long"
        )
    });
    if code_matches {
        return true;
    }
    let message = message.to_ascii_lowercase();
    message.contains("too long for this model")
        || message.contains("prompt is too long")
        || message.contains("maximum prompt length")
        || message.contains("maximum context length")
        || message.contains("context_length_exceeded")
        || (message.contains("current message") && message.contains("exceeds budget"))
}
