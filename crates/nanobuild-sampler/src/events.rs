use nanobuild_types::ConversationResponse;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SamplingEvent {
    StreamStarted {
        request_id: String,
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
    #[error("context overflow: {message}")]
    ContextOverflow { message: String },
    #[error("http {status}: {message}")]
    Http { status: u16, message: String },
    #[error("transport: {message}")]
    Transport { message: String },
    #[error("cancelled")]
    Cancelled,
    #[error("lagged")]
    Lagged,
}
