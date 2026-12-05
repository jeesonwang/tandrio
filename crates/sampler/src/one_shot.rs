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
use crate::client::{
    apply_auth, apply_headers, blocked_redirect_error, endpoint_url, execute_tracked,
    untracked_redirect_client_message, RedirectOutcome, SamplingHttpClient,
};
use crate::config::SamplerConfig;
use crate::events::{is_context_overflow_hint, SamplingError};
use crate::headers::{resolve_request_headers, ResolvedRequestHeaders};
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
    client: SamplingHttpClient,
    guarded: Option<Arc<GuardedAccess>>,
    budget: Option<Arc<ContentBudget>>,
}

impl OneShotSampler {
    /// Construct an unguarded one-shot sampler for native sessions.
    pub fn native(client: impl Into<SamplingHttpClient>) -> Self {
        Self {
            client: client.into(),
            guarded: None,
            budget: None,
        }
    }

    /// Construct an executor-bound one-shot sampler backed by `SamplingAccess` and
    /// an optional shared `ContentBudget`.
    pub fn guarded(
        client: impl Into<SamplingHttpClient>,
        access: Arc<dyn SamplingAccess>,
        budget: Option<Arc<ContentBudget>>,
    ) -> Self {
        let placeholder_scope = ProviderScope::new(ApiBackend::ChatCompletions, "one-shot", "");
        Self {
            client: client.into(),
            guarded: Some(Arc::new(GuardedAccess::new(access, placeholder_scope))),
            budget,
        }
    }

    pub fn is_guarded(&self) -> bool {
        self.guarded.is_some()
    }

    pub fn client(&self) -> &SamplingHttpClient {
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
        if cancel.is_cancelled() {
            return Err(OneShotSamplingError::Cancelled);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let source = Arc::clone(&guarded.source);
        let permit_probe = permit.clone_for_revalidation();
        let recheck = tokio::task::spawn_blocking(move || source.is_current(&permit_probe));
        let current = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
            res = recheck => match res {
                Ok(current) => current,
                Err(_) => return Err(OneShotSamplingError::Access(SamplingAccessError::Unavailable)),
            },
        };
        if !current {
            return Err(OneShotSamplingError::Access(
                SamplingAccessError::AuthRequired,
            ));
        }
        let mut config = permit.snapshot.config.clone();
        config.provider_scope = permit.snapshot.replay_scope.clone();
        complete_once_inner_with_deadline(
            &self.client,
            &config,
            &request,
            max_output_tokens,
            deadline,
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
///
/// The shared client supplies Tandrio's default User-Agent. Caller-supplied
/// clients keep their own defaults. For requests carrying a prompt cache key or
/// dynamic headers, use [`crate::shared_sampling_client`] or
/// [`SamplingHttpClient::from_builder`] to limit redirects to the original origin.
pub async fn complete_once(
    client: impl Into<SamplingHttpClient>,
    config: &SamplerConfig,
    request: &ConversationRequest,
    max_output_tokens: u32,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ConversationResponse, OneShotSamplingError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let payload = normalized_request_payload(config, request)?;
    let client = client.into();
    complete_once_inner_with_deadline(
        &client,
        config,
        &payload,
        max_output_tokens,
        deadline,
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

const MAX_DIAGNOSTIC_ERROR_BODY_BYTES: usize = 64 * 1024;
const ERROR_BODY_GRACE: Duration = Duration::from_millis(200);

#[allow(clippy::too_many_arguments)]
async fn complete_once_inner_with_deadline(
    client: &SamplingHttpClient,
    config: &SamplerConfig,
    request: &RequestPayload,
    max_output_tokens: u32,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    budget: Option<Arc<ContentBudget>>,
) -> Result<ConversationResponse, OneShotSamplingError> {
    if cancel.is_cancelled() {
        return Err(OneShotSamplingError::Cancelled);
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(OneShotSamplingError::Timeout);
    }
    let output_tokens = resolve_one_shot_output_budget(request, config, max_output_tokens)?;
    let mut redactor = ErrorRedactor::from_config(config);
    let headers = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
        resolved = resolve_request_headers(&config.headers, config.header_values) => resolved,
    };
    redactor.add_header_values(&headers.pairs);

    run_single_attempt(
        client,
        config,
        request,
        output_tokens,
        deadline,
        cancel,
        budget,
        &headers,
        &redactor,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_single_attempt(
    client: &SamplingHttpClient,
    config: &SamplerConfig,
    request: &RequestPayload,
    output_tokens: u32,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    budget: Option<Arc<ContentBudget>>,
    headers: &ResolvedRequestHeaders,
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
        let encoded = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
            res = encode_body_off_runtime(
                cancel,
                config.api_backend,
                request.clone(),
                output_tokens,
                config.include_stream_options,
                true,
                budget.clone(),
            ) => res,
        };
        encoded.map_err(|outcome| map_attempt_outcome_error(outcome, redactor))?
    } else {
        encode_body(
            config.api_backend,
            request,
            output_tokens,
            config.include_stream_options,
            true,
            budget.clone(),
        )
        .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?
    };

    let identified = body.get("prompt_cache_key").is_some();
    let same_origin_only = identified || headers.has_dynamic_values;
    if same_origin_only && !client.tracks_redirects() {
        return Err(SamplingError::Config {
            message: untracked_redirect_client_message(identified, headers.has_dynamic_values)
                .into(),
        }
        .into());
    }
    let builder = client.post(&url).json(&body);
    drop(body);
    let builder =
        apply_auth(builder, config.auth_scheme, config.api_key.as_deref()).map_err(|message| {
            OneShotSamplingError::Sampling(redactor.error(SamplingError::Config { message }))
        })?;
    let builder = apply_headers(builder, &headers.pairs).map_err(|message| {
        OneShotSamplingError::Sampling(redactor.error(SamplingError::Config { message }))
    })?;

    let http = builder.build().map_err(|error| {
        redactor.error(SamplingError::Config {
            message: error.to_string(),
        })
    })?;
    let (response, redirect) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
        res = execute_tracked(client, http, same_origin_only) => match res {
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
        },
    };
    drop(_encode_charges);

    let status = response.status().as_u16();
    if redirect == RedirectOutcome::Blocked {
        return Err(blocked_redirect_error(status, identified, headers.has_dynamic_values).into());
    }
    if status != 200 {
        let error = build_http_error(response, status, deadline, cancel).await?;
        return Err(OneShotSamplingError::Sampling(redactor.error(error)));
    }

    let mut session = StreamSession::new(
        StreamKind::from_backend(config.api_backend),
        config.provider_scope.clone(),
    );
    let mut parser = SseParser::default();
    let mut stream = response.bytes_stream();
    let mut parser_budget: Option<ContentReservation> = None;
    let mut retained_budget: Option<ContentReservation> = None;
    let mut charged_retained_bytes: usize = 0;

    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
            next = stream.next() => next,
        };
        let Some(chunk) = chunk else {
            break;
        };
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
        let pending_parser_bytes = parser.buffered_bytes().saturating_add(bytes.len());
        sync_parser_budget(budget.as_ref(), &mut parser_budget, pending_parser_bytes)?;
        let events = parser
            .push(&bytes)
            .map_err(|err| OneShotSamplingError::Sampling(redactor.error(map_sse_error(err))))?;
        let batch_bytes: usize = events
            .iter()
            .map(|ev| ev.event.len().saturating_add(ev.raw_data.len()))
            .sum();
        let _batch_held = reserve_sse_copy(budget.as_ref(), batch_bytes)?;
        sync_parser_budget(budget.as_ref(), &mut parser_budget, parser.buffered_bytes())?;
        for ev in events {
            session
                .apply(&ev)
                .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?;
            charge_retained_session(
                budget.as_ref(),
                &mut retained_budget,
                &mut charged_retained_bytes,
                session.retained_bytes(),
            )?;
            if session.is_finished() {
                return finish_one_shot_session(session, redactor);
            }
        }
    }

    if let Some(ev) = parser
        .finish()
        .map_err(|err| OneShotSamplingError::Sampling(redactor.error(map_sse_error(err))))?
    {
        let _held = reserve_sse_copy(
            budget.as_ref(),
            ev.event.len().saturating_add(ev.raw_data.len()),
        )?;
        drop(parser_budget.take());
        session
            .apply(&ev)
            .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?;
        charge_retained_session(
            budget.as_ref(),
            &mut retained_budget,
            &mut charged_retained_bytes,
            session.retained_bytes(),
        )?;
    } else {
        drop(parser_budget.take());
    }

    if session.is_finished() {
        return finish_one_shot_session(session, redactor);
    }

    let message = session.incomplete_message().to_string();
    Err(OneShotSamplingError::Sampling(
        redactor.error(SamplingError::Transport { message }),
    ))
}

async fn read_error_body_bounded(
    response: reqwest::Response,
    max_bytes: usize,
    body_deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    fail_on_timeout: bool,
) -> Result<String, OneShotSamplingError> {
    if tokio::time::Instant::now() >= body_deadline {
        return if fail_on_timeout {
            Err(OneShotSamplingError::Timeout)
        } else {
            Ok(String::new())
        };
    }
    let mut collected = Vec::new();
    let mut stream = response.bytes_stream();
    while collected.len() < max_bytes {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
            _ = tokio::time::sleep_until(body_deadline) => {
                if fail_on_timeout {
                    return Err(OneShotSamplingError::Timeout);
                }
                break;
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = next else {
            break;
        };
        match chunk {
            Ok(bytes) => {
                let remaining = max_bytes - collected.len();
                let take = bytes.len().min(remaining);
                collected.extend_from_slice(&bytes[..take]);
            }
            Err(err) => {
                if fail_on_timeout && err.is_timeout() {
                    return Err(OneShotSamplingError::Timeout);
                }
                break;
            }
        }
    }
    Ok(String::from_utf8_lossy(&collected).into_owned())
}

async fn build_http_error(
    response: reqwest::Response,
    status: u16,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<SamplingError, OneShotSamplingError> {
    let retry_after_ms_header = header_text(response.headers(), "retry-after-ms");
    let retry_after = header_text(response.headers(), reqwest::header::RETRY_AFTER.as_str());
    let should_retry = header_bool(response.headers(), "x-should-retry");
    let body_deadline = (tokio::time::Instant::now() + ERROR_BODY_GRACE).min(deadline);
    let body = read_error_body_bounded(
        response,
        MAX_DIAGNOSTIC_ERROR_BODY_BYTES,
        body_deadline,
        cancel,
        false,
    )
    .await?;
    let normalized = normalize_provider_error(&body);
    let error_code = normalized.code;
    let hint_message = match normalized.message.as_deref() {
        Some(message) if !message.is_empty() => format!("{message}\n{body}"),
        _ => body.clone(),
    };
    let context_overflow = is_context_overflow_hint(&hint_message, error_code.as_deref());
    let diagnostic =
        diagnostic_provider_body(&body, normalized.message.as_deref(), error_code.as_deref());
    if matches!(status, 401 | 403) {
        return Ok(SamplingError::Auth {
            status,
            message: diagnostic,
        });
    }
    let class = classify_with_retry_hint(
        status,
        &hint_message,
        error_code.as_deref(),
        retry_after_ms_header.as_deref(),
        retry_after.as_deref(),
        should_retry,
    );
    let error = to_error(class, status, &diagnostic, error_code, should_retry);
    if context_overflow && !error.is_context_overflow_hint() {
        Ok(SamplingError::ContextOverflow(Box::new(error)))
    } else {
        Ok(error)
    }
}

fn charge_retained_session(
    budget: Option<&Arc<ContentBudget>>,
    held: &mut Option<ContentReservation>,
    charged_bytes: &mut usize,
    now_retained_bytes: usize,
) -> Result<(), OneShotSamplingError> {
    let delta = now_retained_bytes.saturating_sub(*charged_bytes);
    if delta == 0 {
        return Ok(());
    }
    if let Some(budget) = budget {
        match held {
            None => {
                let res = budget.try_reserve(1, delta).map_err(|err| {
                    OneShotSamplingError::Sampling(SamplingError::BudgetExceeded {
                        bytes: err.requested_bytes,
                    })
                })?;
                *held = Some(res);
            }
            Some(existing) => {
                let mut more = budget.try_reserve(0, delta).map_err(|err| {
                    OneShotSamplingError::Sampling(SamplingError::BudgetExceeded {
                        bytes: err.requested_bytes,
                    })
                })?;
                existing.merge_same_owner(&mut more).map_err(|err| {
                    OneShotSamplingError::Sampling(SamplingError::BudgetExceeded {
                        bytes: err.requested_bytes,
                    })
                })?;
            }
        }
    }
    *charged_bytes = now_retained_bytes;
    Ok(())
}

fn sync_parser_budget(
    budget: Option<&Arc<ContentBudget>>,
    held: &mut Option<ContentReservation>,
    target_bytes: usize,
) -> Result<(), OneShotSamplingError> {
    drop(held.take());
    let Some(budget) = budget else {
        return Ok(());
    };
    if target_bytes == 0 {
        return Ok(());
    }
    let res = budget.try_reserve(1, target_bytes).map_err(|err| {
        OneShotSamplingError::Sampling(SamplingError::BudgetExceeded {
            bytes: err.requested_bytes,
        })
    })?;
    *held = Some(res);
    Ok(())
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
