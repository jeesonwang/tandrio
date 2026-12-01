use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use protocol::{
    ApiBackend, ContentBudget, ContentReservation, ConversationRequest, ConversationResponse,
    ProviderScope, RequestPayload,
};
use tokio_util::sync::CancellationToken;

use crate::access::{GuardedAccess, SamplingAccess, SamplingAccessError, SamplingPermit};
use crate::actor::{
    diagnostic_provider_body, encode_body, encode_body_off_runtime, finish_session, header_bool,
    header_text, map_sse_error, AttemptOutcome, StreamSession,
};
use crate::budget::{
    estimate_request_token_budget, minimum_output_tokens, resolve_output_budget,
    REQUEST_TOKEN_SAFETY_MARGIN,
};
use crate::client::{apply_auth, apply_headers, endpoint_url};
use crate::config::SamplerConfig;
use crate::events::{is_context_overflow_hint, SamplingError};
use crate::provider_error::normalize_provider_error;
use crate::redact::ErrorRedactor;
use crate::retry::{classify_with_retry_hint, to_error};
use crate::stream::{SseParser, StreamKind};

/// Failure returned by bounded, zero-retry one-shot side-channel sampling.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OneShotSamplingError {
    #[error("one-shot sampling timed out")]
    Timeout,
    #[error("one-shot sampling cancelled")]
    Cancelled,
    #[error("output budget of {available} tokens is below minimum {minimum}")]
    BudgetShortfall { available: u32, minimum: u32 },
    #[error(transparent)]
    Access(#[from] SamplingAccessError),
    #[error(transparent)]
    Sampling(#[from] SamplingError),
}

/// Executor-bound handle for bounded, zero-retry one-shot side-channel sampling.
pub struct OneShotSampler {
    client: reqwest::Client,
    guarded: Option<Arc<GuardedAccess>>,
    budget: Option<Arc<ContentBudget>>,
}

impl OneShotSampler {
    /// Construct an unguarded one-shot sampler for native sessions.
    pub fn native(client: reqwest::Client) -> Self {
        Self {
            client,
            guarded: None,
            budget: None,
        }
    }

    /// Construct an executor-bound one-shot sampler backed by `SamplingAccess` and
    /// an optional shared `ContentBudget`.
    pub fn guarded(
        client: reqwest::Client,
        access: Arc<dyn SamplingAccess>,
        budget: Option<Arc<ContentBudget>>,
    ) -> Self {
        let placeholder_scope = ProviderScope::new(ApiBackend::ChatCompletions, "one-shot", "");
        Self {
            client,
            guarded: Some(Arc::new(GuardedAccess::new(access, placeholder_scope))),
            budget,
        }
    }

    pub fn is_guarded(&self) -> bool {
        self.guarded.is_some()
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Acquire a per-turn permit bound to this `OneShotSampler` executor identity.
    pub fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError> {
        let guarded = self
            .guarded
            .as_ref()
            .ok_or(SamplingAccessError::Unavailable)?;
        guarded.begin(scope)
    }

    /// Execute a single bounded one-shot completion using a permit bound to this
    /// sampler instance. Validates budget ownership, executor identity, access
    /// owner, currentness, replay scope, model, and context budget before any HTTP call.
    pub async fn complete_once_with_permit(
        &self,
        permit: &SamplingPermit,
        request: impl Into<RequestPayload>,
        max_output_tokens: u32,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ConversationResponse, OneShotSamplingError> {
        let guarded = self
            .guarded
            .as_ref()
            .ok_or(SamplingAccessError::OwnerMismatch)?;
        let request = request.into();
        if let Some(budget) = &self.budget {
            if !request.belongs_to(budget) {
                return Err(OneShotSamplingError::Access(
                    SamplingAccessError::ContentBudgetExceeded,
                ));
            }
        }
        guarded.validate_submission(permit, &request.provider_scope)?;
        if request.model != permit.scope().model {
            return Err(OneShotSamplingError::Access(
                SamplingAccessError::ScopeMismatch,
            ));
        }
        if !guarded.source.is_current(permit) {
            return Err(OneShotSamplingError::Access(
                SamplingAccessError::AuthRequired,
            ));
        }
        let mut config = permit.snapshot.config.clone();
        config.provider_scope = permit.snapshot.replay_scope.clone();
        complete_once_inner(
            &self.client,
            &config,
            &request,
            max_output_tokens,
            timeout,
            cancel,
            self.budget.clone(),
        )
        .await
    }

    /// Execute a single bounded one-shot completion on a native sampler.
    /// Guarded samplers reject this path and require [`Self::complete_once_with_permit`].
    pub async fn complete_once_native(
        &self,
        config: &SamplerConfig,
        request: &ConversationRequest,
        max_output_tokens: u32,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ConversationResponse, OneShotSamplingError> {
        if self.guarded.is_some() {
            return Err(OneShotSamplingError::Access(
                SamplingAccessError::AuthRequired,
            ));
        }
        complete_once(
            &self.client,
            config,
            request,
            max_output_tokens,
            timeout,
            cancel,
        )
        .await
    }
}

/// Execute a single bounded, zero-retry streaming request and collect the
/// complete `ConversationResponse`.
pub async fn complete_once(
    client: &reqwest::Client,
    config: &SamplerConfig,
    request: &ConversationRequest,
    max_output_tokens: u32,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ConversationResponse, OneShotSamplingError> {
    let payload = normalized_request_payload(config, request)?;
    complete_once_inner(
        client,
        config,
        &payload,
        max_output_tokens,
        timeout,
        cancel,
        None,
    )
    .await
}

fn normalized_request_payload(
    config: &SamplerConfig,
    request: &ConversationRequest,
) -> Result<RequestPayload, OneShotSamplingError> {
    let payload = RequestPayload::from(request.clone());
    if !payload.provider_scope.provider_id.trim().is_empty() && !payload.model.is_empty() {
        return Ok(payload);
    }
    let scope = if payload.provider_scope.provider_id.trim().is_empty() {
        &config.provider_scope
    } else {
        &payload.provider_scope
    };
    let mut builder = payload
        .try_to_builder()
        .map_err(|_| OneShotSamplingError::Sampling(SamplingError::BudgetExceeded { bytes: 0 }))?;
    builder
        .set_route(scope)
        .map_err(|_| OneShotSamplingError::Sampling(SamplingError::BudgetExceeded { bytes: 0 }))?;
    Ok(builder.freeze())
}

fn resolve_one_shot_output_budget(
    request: &ConversationRequest,
    config: &SamplerConfig,
    max_output_tokens: u32,
) -> Result<u32, OneShotSamplingError> {
    let estimate = estimate_request_token_budget(request);
    let minimum = minimum_output_tokens(config.api_backend);
    if config.context_window > 0 {
        let remaining_room = config
            .context_window
            .saturating_sub(estimate.conservative_input_tokens())
            .saturating_sub(REQUEST_TOKEN_SAFETY_MARGIN);
        if remaining_room < u64::from(minimum) {
            return Err(OneShotSamplingError::BudgetShortfall {
                available: remaining_room.min(u64::from(u32::MAX)) as u32,
                minimum,
            });
        }
    }
    let configured_max = if config.max_completion_tokens > 0 {
        max_output_tokens.min(config.max_completion_tokens)
    } else {
        max_output_tokens
    };
    if configured_max < minimum {
        return Err(OneShotSamplingError::BudgetShortfall {
            available: configured_max,
            minimum,
        });
    }
    if config.context_window == 0 {
        return Ok(configured_max);
    }
    resolve_output_budget(estimate, config.context_window, configured_max, minimum).map_err(
        |shortfall| OneShotSamplingError::BudgetShortfall {
            available: shortfall.available,
            minimum: shortfall.minimum,
        },
    )
}

async fn complete_once_inner(
    client: &reqwest::Client,
    config: &SamplerConfig,
    request: &RequestPayload,
    max_output_tokens: u32,
    timeout: Duration,
    cancel: &CancellationToken,
    budget: Option<Arc<ContentBudget>>,
) -> Result<ConversationResponse, OneShotSamplingError> {
    if cancel.is_cancelled() {
        return Err(OneShotSamplingError::Cancelled);
    }
    let output_tokens = resolve_one_shot_output_budget(request, config, max_output_tokens)?;
    let redactor = ErrorRedactor::from_config(config);

    let run = run_single_attempt(
        client,
        config,
        request,
        output_tokens,
        cancel,
        budget,
        &redactor,
    );
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(OneShotSamplingError::Cancelled),
        result = tokio::time::timeout(timeout, run) => match result {
            Ok(outcome) => outcome,
            Err(_elapsed) => Err(OneShotSamplingError::Timeout),
        },
    }
}

async fn run_single_attempt(
    client: &reqwest::Client,
    config: &SamplerConfig,
    request: &RequestPayload,
    output_tokens: u32,
    cancel: &CancellationToken,
    budget: Option<Arc<ContentBudget>>,
    redactor: &ErrorRedactor,
) -> Result<ConversationResponse, OneShotSamplingError> {
    let url = endpoint_url(
        &config.base_url,
        config.api_backend.path(),
        &config.query_params,
    )
    .map_err(|message| {
        OneShotSamplingError::Sampling(redactor.error(SamplingError::Config { message }))
    })?;

    let (body, _encode_charges) = if crate::image_prepare::request_has_images(request) {
        encode_body_off_runtime(
            cancel,
            config.api_backend,
            request.clone(),
            output_tokens,
            config.include_stream_options,
            budget.clone(),
        )
        .await
        .map_err(|outcome| map_attempt_outcome_error(outcome, redactor))?
    } else {
        encode_body(
            config.api_backend,
            request,
            output_tokens,
            config.include_stream_options,
            budget.clone(),
        )
        .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?
    };

    let builder = client.post(&url).json(&body);
    let builder =
        apply_auth(builder, config.auth_scheme, config.api_key.as_deref()).map_err(|message| {
            OneShotSamplingError::Sampling(redactor.error(SamplingError::Config { message }))
        })?;
    let builder = apply_headers(builder, &config.headers).map_err(|message| {
        OneShotSamplingError::Sampling(redactor.error(SamplingError::Config { message }))
    })?;

    let response = match builder.send().await {
        Ok(response) => response,
        Err(err) => {
            if err.is_timeout() {
                return Err(OneShotSamplingError::Timeout);
            }
            return Err(OneShotSamplingError::Sampling(redactor.error(
                SamplingError::Transport {
                    message: err.to_string(),
                },
            )));
        }
    };

    let status = response.status().as_u16();
    if status != 200 {
        let error = build_http_error(response, status).await?;
        return Err(OneShotSamplingError::Sampling(redactor.error(error)));
    }

    let mut session = StreamSession::new(
        StreamKind::from_backend(config.api_backend),
        config.provider_scope.clone(),
    );
    let mut parser = SseParser::default();
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(err) => {
                if err.is_timeout() {
                    return Err(OneShotSamplingError::Timeout);
                }
                return Err(OneShotSamplingError::Sampling(redactor.error(
                    SamplingError::Transport {
                        message: err.to_string(),
                    },
                )));
            }
        };
        let events = parser
            .push(&bytes)
            .map_err(|err| OneShotSamplingError::Sampling(redactor.error(map_sse_error(err))))?;
        for ev in events {
            let _held = reserve_sse_copy(budget.as_ref(), ev.raw_data.len())?;
            session
                .apply(&ev)
                .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?;
            if session.is_finished() {
                return finish_one_shot_session(session, redactor);
            }
        }
    }

    if let Some(ev) = parser
        .finish()
        .map_err(|err| OneShotSamplingError::Sampling(redactor.error(map_sse_error(err))))?
    {
        let _held = reserve_sse_copy(budget.as_ref(), ev.raw_data.len())?;
        session
            .apply(&ev)
            .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?;
    }

    if session.is_finished() {
        return finish_one_shot_session(session, redactor);
    }

    let message = session.incomplete_message().to_string();
    Err(OneShotSamplingError::Sampling(
        redactor.error(SamplingError::Transport { message }),
    ))
}

async fn build_http_error(
    response: reqwest::Response,
    status: u16,
) -> Result<SamplingError, OneShotSamplingError> {
    let retry_after_ms_header = header_text(response.headers(), "retry-after-ms");
    let retry_after = header_text(response.headers(), reqwest::header::RETRY_AFTER.as_str());
    let should_retry = header_bool(response.headers(), "x-should-retry");
    let body = match response.text().await {
        Ok(text) => text,
        Err(err) => {
            if err.is_timeout() {
                return Err(OneShotSamplingError::Timeout);
            }
            String::new()
        }
    };
    let normalized = normalize_provider_error(&body);
    let error_code = normalized.code;
    let hint_message = match normalized.message.as_deref() {
        Some(message) if !message.is_empty() => format!("{message}\n{body}"),
        _ => body.clone(),
    };
    let context_overflow = is_context_overflow_hint(&hint_message, error_code.as_deref());
    let class = classify_with_retry_hint(
        status,
        &hint_message,
        error_code.as_deref(),
        retry_after_ms_header.as_deref(),
        retry_after.as_deref(),
        should_retry,
    );
    let diagnostic =
        diagnostic_provider_body(&body, normalized.message.as_deref(), error_code.as_deref());
    let error = to_error(class, status, &diagnostic, error_code, should_retry);
    if context_overflow && !error.is_context_overflow_hint() {
        Ok(SamplingError::ContextOverflow(Box::new(error)))
    } else {
        Ok(error)
    }
}

fn reserve_sse_copy(
    budget: Option<&Arc<ContentBudget>>,
    bytes: usize,
) -> Result<Option<ContentReservation>, OneShotSamplingError> {
    let Some(budget) = budget else {
        return Ok(None);
    };
    budget.try_reserve(1, bytes).map(Some).map_err(|err| {
        OneShotSamplingError::Sampling(SamplingError::BudgetExceeded {
            bytes: err.requested_bytes,
        })
    })
}

fn finish_one_shot_session(
    session: StreamSession,
    redactor: &ErrorRedactor,
) -> Result<ConversationResponse, OneShotSamplingError> {
    match finish_session(session) {
        AttemptOutcome::Success(response) => Ok(response),
        AttemptOutcome::Fatal(err) => Err(OneShotSamplingError::Sampling(redactor.error(err))),
        AttemptOutcome::Retry { final_error, .. } => {
            Err(OneShotSamplingError::Sampling(redactor.error(final_error)))
        }
        AttemptOutcome::Cancelled => Err(OneShotSamplingError::Cancelled),
    }
}

fn map_attempt_outcome_error(
    outcome: AttemptOutcome,
    redactor: &ErrorRedactor,
) -> OneShotSamplingError {
    match outcome {
        AttemptOutcome::Cancelled => OneShotSamplingError::Cancelled,
        AttemptOutcome::Fatal(err)
        | AttemptOutcome::Retry {
            final_error: err, ..
        } => OneShotSamplingError::Sampling(redactor.error(err)),
        AttemptOutcome::Success(_) => OneShotSamplingError::Sampling(SamplingError::Transport {
            message: "unexpected attempt outcome".into(),
        }),
    }
}
