//! Diagnostics live alongside the logical request, never in the provider body.
//! Only fixed categories and public identifiers cross this boundary.
use crate::{Delta, EndpointRedactor, OneShotSamplingError, SamplerConfig, SamplingError};
use protocol::{ConversationRequest, ConversationResponse, RequestTraceContext};
use std::time::{Duration, Instant};

tokio::task_local! {
    static AUX_CONTEXT: RequestTraceContext;
}

/// Scope correlation to this future, even when several sessions share an executor.
pub async fn with_request_trace<T>(
    context: RequestTraceContext,
    future: impl std::future::Future<Output = T>,
) -> T {
    AUX_CONTEXT.scope(context, future).await
}

macro_rules! request_event {
    ($trace:expr, $level:ident, $kind:expr, $($fields:tt)*) => {{
        let t = &$trace;
        tracing::event!(target: "sampler::request", tracing::Level::$level,
            kind = $kind, request_id = t.id.as_str(), request_kind = t.context.request_kind,
            session_id = t.session(), turn_id = t.context.turn_id.as_deref(),
            parent_session_id = t.context.parent_session_id.as_deref(),
            tool_call_id = t.context.tool_call_id.as_deref(), epoch = t.context.history_epoch,
            model = t.model.as_str(), provider = t.provider.as_str(), backend = t.backend,
            attempt = t.attempt, $($fields)*);
    }};
}
pub(crate) use request_event;

pub(crate) struct RequestTrace {
    pub(crate) id: String,
    pub(crate) context: RequestTraceContext,
    pub(crate) model: String,
    pub(crate) provider: String,
    pub(crate) backend: &'static str,
    pub(crate) attempt: u32,
    start: Instant,
    stage: &'static str,
    stage_start: Instant,
    send_at: Option<Instant>,
    stream_at: Option<Instant>,
    pub(crate) status: Option<u16>,
    response_headers_ms: Option<u64>,
    // The retry policy also counts provider-side tool events without a text delta.
    pub(crate) saw_output: bool,
    first_token_ms: Option<u64>,
    first_text_ms: Option<u64>,
    auth: Duration,
    encode: Duration,
    images: Duration,
    finished: bool,
}

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

impl RequestTrace {
    pub(crate) fn auxiliary(config: &SamplerConfig, request: &ConversationRequest) -> Self {
        let context = AUX_CONTEXT
            .try_with(Clone::clone)
            .unwrap_or_else(|_| RequestTraceContext {
                request_kind: "one_shot",
                ..Default::default()
            });
        Self::new(config, request, &uuid::Uuid::now_v7().to_string(), context)
    }

    pub(crate) fn streaming(
        config: &SamplerConfig,
        request: &protocol::RequestPayload,
        id: &str,
    ) -> Self {
        let context = request
            .trace_context()
            .cloned()
            .unwrap_or_else(|| RequestTraceContext {
                request_kind: "main",
                ..Default::default()
            });
        Self::new(config, request, id, context)
    }

    fn new(
        config: &SamplerConfig,
        request: &ConversationRequest,
        id: &str,
        mut context: RequestTraceContext,
    ) -> Self {
        let redactor = EndpointRedactor::from_config(config);
        let safe = |s: &str| {
            if s.len() > 256
                || s.chars().any(char::is_control)
                || redactor.contains_endpoint_value(s)
            {
                "<redacted>".to_owned()
            } else {
                s.to_owned()
            }
        };
        context.session_id = redactor.trace_id(&context.session_id);
        context.turn_id = context.turn_id.as_deref().map(|id| redactor.trace_id(id));
        context.parent_session_id = context
            .parent_session_id
            .as_deref()
            .map(|id| redactor.trace_id(id));
        context.tool_call_id = context.tool_call_id.as_deref().map(safe);
        // Match the route normalization used for incomplete native requests.
        let model = if request.provider_scope.provider_id.trim().is_empty() {
            &config.provider_scope.model
        } else if request.model.is_empty() {
            &request.provider_scope.model
        } else {
            &request.model
        };
        let trace = Self {
            id: redactor.trace_id(id),
            context,
            model: safe(model),
            provider: safe(&config.provider_scope.provider_id),
            backend: config.api_backend.as_str(),
            attempt: 0,
            start: Instant::now(),
            stage: "preflight",
            stage_start: Instant::now(),
            send_at: None,
            stream_at: None,
            status: None,
            response_headers_ms: None,
            saw_output: false,
            first_token_ms: None,
            first_text_ms: None,
            auth: Duration::ZERO,
            encode: Duration::ZERO,
            images: Duration::ZERO,
            finished: false,
        };
        request_event!(
            trace,
            DEBUG,
            "request_started",
            input_items = request.items.len(),
            tool_count = request.tools.len()
        );
        trace
    }

    pub(crate) fn session(&self) -> Option<&str> {
        (!self.context.session_id.is_empty()).then_some(self.context.session_id.as_str())
    }

    pub(crate) fn stage(&mut self, stage: &'static str) {
        self.stage = stage;
        self.stage_start = Instant::now();
        if stage == "backoff" {
            self.stream_at = None;
        }
    }

    pub(crate) fn authenticated(&mut self) {
        self.auth += self.stage_start.elapsed();
        self.stage = "build_http";
    }

    pub(crate) fn encoded(&mut self, images: Duration) {
        self.images += images;
        self.encode += self.stage_start.elapsed().saturating_sub(images);
        self.stage = "build_http";
    }

    pub(crate) fn sending(&mut self) {
        self.attempt += 1;
        self.saw_output = false;
        self.status = None;
        self.response_headers_ms = None;
        self.stream_at = None;
        self.stage = "response_headers";
        self.send_at = Some(Instant::now());
    }

    pub(crate) fn headers(&mut self, status: u16) {
        self.response_headers_ms = self.send_at.map(|t| ms(t.elapsed()));
        self.status = Some(status);
        self.stage = if status == 200 {
            "stream"
        } else {
            "http_error"
        };
        if status == 200 {
            self.stream_at = Some(Instant::now());
        }
    }

    pub(crate) fn delta(&mut self, delta: &Delta) {
        if self.first_text_ms.is_some() {
            return;
        }
        let text = match delta {
            Delta::Text(s) if !s.is_empty() => true,
            _ if self.first_token_ms.is_some() => return,
            Delta::Thinking(s) if !s.is_empty() => false,
            Delta::Tool {
                name,
                arguments_delta,
                ..
            } if name.as_ref().is_some_and(|s| !s.is_empty())
                || arguments_delta.as_ref().is_some_and(|s| !s.is_empty()) =>
            {
                false
            }
            Delta::ToolDone { .. } => false,
            _ => return,
        };
        let elapsed = ms(self.start.elapsed());
        self.first_token_ms.get_or_insert(elapsed);
        if text {
            self.first_text_ms = Some(elapsed);
        }
    }

    pub(crate) fn retry(&mut self, reason: &'static str) {
        request_event!(
            self,
            INFO,
            "provider_fallback",
            reason,
            status = self.status
        );
        self.stage = "retry";
    }

    pub(crate) fn interrupted(&self, will_retry: bool) {
        request_event!(
            self,
            WARN,
            "stream_interrupted",
            will_retry,
            had_output = self.saw_output,
            elapsed_ms = ms(self.start.elapsed())
        );
    }

    pub(crate) fn complete(&mut self, response: &ConversationResponse) {
        self.finish(Some(response), None);
    }

    pub(crate) fn fail(&mut self, error: &SamplingError) {
        let category = match error {
            SamplingError::Auth { .. } => "auth",
            SamplingError::Api { .. } | SamplingError::Stream { .. }
                if error.is_context_overflow_hint() =>
            {
                "context_overflow"
            }
            SamplingError::Api { .. } => "api",
            SamplingError::Config { .. } => "config",
            SamplingError::ProviderState(_) => "provider_state",
            SamplingError::Protocol { .. } => "protocol",
            SamplingError::MaxTokensTruncation => "max_tokens",
            SamplingError::ContextWindowExceeded | SamplingError::ContextOverflow(_) => {
                "context_overflow"
            }
            SamplingError::OutputBudget { .. } => "output_budget",
            SamplingError::Stream { .. } => "stream",
            SamplingError::Transport { .. } => "transport",
            SamplingError::Image { .. } => "image",
            SamplingError::Cancelled => "cancelled",
            SamplingError::Lagged => "lagged",
            SamplingError::BudgetExceeded { .. } => "content_budget",
            SamplingError::ProviderRefusal { .. } => "provider_refusal",
        };
        if self.stage == "stream" && category == "transport" {
            self.interrupted(false);
        }
        self.finish(None, Some(category));
    }

    pub(crate) fn fail_once(&mut self, error: &OneShotSamplingError) {
        let category = match error {
            OneShotSamplingError::Sampling(err) => return self.fail(err),
            OneShotSamplingError::Cancelled => "cancelled",
            OneShotSamplingError::Timeout => "timeout",
            OneShotSamplingError::Access(_) => "access",
            OneShotSamplingError::ContextHeadroom { .. } => "context_headroom",
            OneShotSamplingError::ContentBudget { .. } => "content_budget",
            OneShotSamplingError::OutputLimit { .. } => "output_budget",
            OneShotSamplingError::StructuredResponse { .. } => "structured_response",
        };
        self.finish(None, Some(category));
    }

    fn finish(&mut self, response: Option<&ConversationResponse>, error: Option<&'static str>) {
        self.finished = true;
        // An early return during auth or encoding bypasses the normal stage boundary.
        match self.stage {
            "auth" => self.auth += self.stage_start.elapsed(),
            "encode" => self.encode += self.stage_start.elapsed(),
            _ => {}
        }
        let usage = response.and_then(|r| r.usage.as_ref());
        macro_rules! terminal {
            ($level:ident, $event:literal) => {
                request_event!(
                    self,
                    $level,
                    $event,
                    stage = self.stage,
                    status = self.status,
                    error_kind = error,
                    retries = self.attempt.saturating_sub(1),
                    auth_ms = ms(self.auth),
                    encode_ms = ms(self.encode),
                    image_prepare_ms = ms(self.images),
                    response_headers_ms = self.response_headers_ms,
                    first_token_ms = self.first_token_ms,
                    first_text_ms = self.first_text_ms,
                    stream_ms = self.stream_at.map(|t| ms(t.elapsed())),
                    total_ms = ms(self.start.elapsed()),
                    stop_reason = response
                        .and_then(|r| r.stop_reason.as_ref())
                        .map(|s| format!("{s:?}"))
                        .as_deref(),
                    input_tokens = usage.and_then(protocol::TokenUsage::measured_input),
                    output_tokens = usage.and_then(|u| u.output_tokens),
                    cached_input_tokens = usage.and_then(|u| u.cached_input_tokens),
                    cache_creation_input_tokens = usage.and_then(|u| u.cache_creation_input_tokens),
                    reasoning_tokens = usage.and_then(|u| u.reasoning_tokens),
                    total_tokens = usage.and_then(|u| u.total_tokens)
                )
            };
        }
        match error {
            None => terminal!(INFO, "request_completed"),
            Some("cancelled" | "dropped") => terminal!(DEBUG, "request_cancelled"),
            Some(_) => terminal!(WARN, "request_failed"),
        }
    }
}

impl Drop for RequestTrace {
    fn drop(&mut self) {
        if !self.finished && !std::thread::panicking() {
            self.finish(None, Some("dropped"));
        }
    }
}
