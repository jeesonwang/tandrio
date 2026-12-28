mod access;
mod actor;
mod budget;
mod client;
mod config;
mod delivery;
mod events;
mod handle;
mod headers;
mod image_prepare;
pub use image_prepare::{limit_request_images, ImageBudget};
mod messages_cache;
mod models;
mod one_shot;
mod provider_error;
mod redact;
pub use redact::ErrorRedactor as EndpointRedactor;
mod request_trace;
pub use request_trace::with_request_trace;
mod retry;
mod stream;
mod structured_response;
pub use structured_response::StructuredResponseFailure;
mod windows;

#[cfg(feature = "test-util")]
pub mod scripted;

pub use access::{
    DirectorySeed, SamplingAccess, SamplingAccessError, SamplingAuthority, SamplingOwner,
    SamplingPermit,
};
pub use budget::{
    conservative_text_tokens, estimate_request_token_budget, estimate_with_parts,
    max_input_for_next_request, minimum_output_tokens, resolve_output_budget,
    OutputBudgetShortfall, RequestTokenEstimate, TokenPart, REQUEST_TOKEN_SAFETY_MARGIN,
};
pub use client::{
    endpoint_url, shared_sampling_client, validate_configured_header_name, validate_header,
    validate_http_url, SamplingHttpClient,
};
pub use config::{
    derive_provider_scope, CacheTraceFields, ProviderScopeError, SamplerConfig,
    DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS,
};
pub use events::{SamplingError, SamplingEvent};
pub use handle::{
    AttemptWindow, EndpointUpdate, EndpointUpdateFailure, NativeTurnBinding, RoutePreview,
    SamplerHandle, TurnSampling,
};
pub use headers::{
    invalidate_header_command_keys, invalidate_header_commands, is_protected_header_name,
    is_sensitive_header_name, resolve_request_headers, resolve_request_headers_in_dir,
    HeaderValues, ResolvedRequestHeaders, DEFAULT_USER_AGENT,
};
pub use models::{discover_standard_models, DiscoveredModel, DiscoveryRequest, WindowCard};
pub use one_shot::{
    complete_once, ContextHeadroomEvidence, OneShotCompletion, OneShotFailure, OneShotSampler,
    OneShotSamplingError, SamplingEndpointIdentity,
};
pub use retry::{classify_http_retry_reason, is_rate_limit_hint, RetryReasonKind};
pub use stream::chat_completions::ChatCompletionsAccumulator;
pub use stream::messages::MessagesAccumulator;
pub use stream::responses::ResponsesAccumulator;
pub use stream::{Delta, ParsedSseEvent, SseParseError, SseParser, MAX_SSE_EVENT_BYTES};
pub use windows::{ModelWindows, WindowKind, WindowValue};

#[cfg(feature = "test-util")]
pub use scripted::{
    scripted_handle, scripted_handle_with_event_capacity, scripted_handle_with_limits, PreludeGate,
    ScriptedProbe, ScriptedResponse,
};
