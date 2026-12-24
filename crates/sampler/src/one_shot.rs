use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use protocol::{
    ApiBackend, ContentBudget, ContentReservation, ConversationItem, ConversationRequest,
    ConversationResponse, ProviderScope, RequestPayload, ToolChoice,
};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::access::{GuardedAccess, SamplingAccess, SamplingAccessError, SamplingPermit};
use crate::actor::{
    diagnostic_provider_body, encode_body, encode_body_off_runtime, finish_session, header_bool,
    header_text, map_sse_error, AttemptOutcome, StreamSession,
};
use crate::budget::{minimum_output_tokens, REQUEST_TOKEN_SAFETY_MARGIN};
use crate::client::{
    apply_auth, apply_headers, blocked_redirect_error, endpoint_url, execute_tracked,
    untracked_redirect_client_message, RedirectOutcome, RedirectScope, SamplingHttpClient,
};
use crate::config::SamplerConfig;
use crate::events::{is_context_overflow_hint, SamplingError};
use crate::headers::{
    invalidate_header_command_keys, resolve_request_headers_in_dir, ResolvedRequestHeaders,
};
use crate::provider_error::normalize_provider_error;
use crate::redact::ErrorRedactor;
use crate::request_trace::RequestTrace;
use crate::retry::{classify_stream_payload, classify_with_retry_hint, to_error, RetryClass};
use crate::stream::{ParsedSseEvent, SseParseError, SseParser, StreamKind};
use crate::structured_response::{
    explicit_tool_rejection, StructuredResponseFailure, StructuredResponseGuard,
};

/// Failure returned by bounded, zero-retry one-shot side-channel sampling.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OneShotSamplingError {
    #[error("one-shot sampling timed out")]
    Timeout,
    #[error("one-shot sampling cancelled")]
    Cancelled,
    #[error("output budget of {available} tokens is below minimum {minimum}")]
    OutputLimit { available: u32, minimum: u32 },
    #[error(transparent)]
    Access(#[from] SamplingAccessError),
    #[error(transparent)]
    Sampling(#[from] SamplingError),
    #[error("context headroom of {available} tokens is below minimum {minimum}")]
    ContextHeadroom { available: u32, minimum: u32 },
    #[error("content budget exceeded: {bytes} bytes")]
    ContentBudget { bytes: usize },
    #[error("{failure}")]
    StructuredResponse { failure: StructuredResponseFailure },
}

impl From<StructuredResponseFailure> for OneShotSamplingError {
    fn from(failure: StructuredResponseFailure) -> Self {
        Self::StructuredResponse { failure }
    }
}

/// Result of a zero-retry auxiliary sample with its actual named-tool endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct OneShotCompletion {
    pub response: ConversationResponse,
    pub endpoint: Option<SamplingEndpointIdentity>,
}

impl std::fmt::Debug for OneShotCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneShotCompletion")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// Headroom established by the actual request budget or an explicit provider error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextHeadroomEvidence {
    Unknown,
    Sufficient,
    Insufficient,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct OneShotFailure {
    pub error: OneShotSamplingError,
    pub endpoint: Option<SamplingEndpointIdentity>,
    pub context_headroom: ContextHeadroomEvidence,
}

impl From<OneShotSamplingError> for OneShotFailure {
    fn from(error: OneShotSamplingError) -> Self {
        Self {
            error,
            endpoint: None,
            context_headroom: ContextHeadroomEvidence::Unknown,
        }
    }
}

impl From<SamplingAccessError> for OneShotFailure {
    fn from(error: SamplingAccessError) -> Self {
        OneShotSamplingError::Access(error).into()
    }
}

/// Safe diagnostic identity for the endpoint used to construct the HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SamplingEndpointIdentity {
    pub provider_id: String,
    pub model: String,
    pub backend: ApiBackend,
    pub origin: String,
    pub endpoint_id: String,
}

impl SamplingEndpointIdentity {
    /// Identify the resolved URL of the request sent by a transport.
    pub fn from_url(config: &SamplerConfig, url: &str) -> Result<Self, StructuredResponseFailure> {
        let origin = reqwest::Url::parse(url)
            .map_err(|_| StructuredResponseFailure::ContractViolation)?
            .origin()
            .ascii_serialization();
        let mut endpoint_id = format!("{:x}", Sha256::digest(url.as_bytes()));
        endpoint_id.truncate(16);
        let redactor = ErrorRedactor::from_config(config);
        let dynamic = config
            .header_values
            .may_resolve_credentials(&config.headers);
        let identifier = |value: &str| {
            if dynamic || redactor.contains_endpoint_value(value) {
                "<redacted>".to_owned()
            } else {
                value.to_owned()
            }
        };
        Ok(Self {
            provider_id: identifier(&config.provider_scope.provider_id),
            model: identifier(&config.model),
            backend: config.api_backend,
            origin,
            endpoint_id,
        })
    }
}

struct OneShotEndpoint {
    url: String,
    identity: Option<SamplingEndpointIdentity>,
}

impl OneShotEndpoint {
    fn url(config: &SamplerConfig) -> Result<String, OneShotSamplingError> {
        endpoint_url(
            &config.base_url,
            config.api_backend.path(),
            &config.query_params,
        )
        .map_err(|message| {
            ErrorRedactor::from_config(config)
                .error(SamplingError::Config { message })
                .into()
        })
    }

    fn resolve(config: &SamplerConfig, choice: &ToolChoice) -> Result<Self, OneShotSamplingError> {
        let url = Self::url(config)?;
        let identity = if matches!(choice, ToolChoice::Named(_)) {
            Some(SamplingEndpointIdentity::from_url(config, &url)?)
        } else {
            None
        };
        Ok(Self { url, identity })
    }

    fn failure(
        &self,
        error: OneShotSamplingError,
        mut headroom: ContextHeadroomEvidence,
    ) -> OneShotFailure {
        let error = match error {
            OneShotSamplingError::ContextHeadroom { .. } => {
                headroom = ContextHeadroomEvidence::Insufficient;
                error
            }
            OneShotSamplingError::Sampling(SamplingError::BudgetExceeded { bytes }) => {
                OneShotSamplingError::ContentBudget { bytes }
            }
            OneShotSamplingError::Sampling(mut source) => {
                let overflow = source.is_context_overflow_hint();
                if overflow {
                    headroom = ContextHeadroomEvidence::Insufficient;
                }
                if self.identity.is_some() {
                    source = named_sampling_error(source);
                    if overflow && !source.is_context_overflow_hint() {
                        source = SamplingError::ContextOverflow(Box::new(source));
                    }
                }
                OneShotSamplingError::Sampling(source)
            }
            other => other,
        };
        OneShotFailure {
            error,
            endpoint: self.identity.clone(),
            context_headroom: headroom,
        }
    }
}

// Diagnostics for a forced tool must never expose provider text, URLs, or credentials.
// Retain the typed source, HTTP status and retry policy for the caller.
fn named_sampling_error(error: SamplingError) -> SamplingError {
    let message = || "named tool request failed".to_string();
    match error {
        SamplingError::Auth { status, .. } => SamplingError::Auth {
            status,
            message: message(),
        },
        SamplingError::Api {
            status,
            should_retry,
            ..
        } => SamplingError::Api {
            status,
            should_retry,
            error_code: None,
            message: message(),
        },
        SamplingError::Transport { .. } => SamplingError::Transport { message: message() },
        SamplingError::Config { .. } => SamplingError::Config { message: message() },
        SamplingError::Stream {
            should_retry,
            error_code,
            ..
        } => SamplingError::Stream {
            should_retry,
            error_code: error_code.filter(|code| code == "authentication_error"),
            message: message(),
        },
        SamplingError::Image { .. } => SamplingError::Image { message: message() },
        SamplingError::ProviderRefusal { .. } => {
            SamplingError::ProviderRefusal { message: message() }
        }
        SamplingError::ProviderState(mut state) => {
            match &mut state {
                protocol::ProviderStateError::InvalidRawItem { id, .. }
                | protocol::ProviderStateError::ItemTooLarge { id, .. } => *id = None,
                protocol::ProviderStateError::UnfinishedToolGroup { missing_call_ids } => {
                    missing_call_ids.clear()
                }
                _ => {}
            }
            SamplingError::ProviderState(state)
        }
        SamplingError::ContextOverflow(inner) => {
            SamplingError::ContextOverflow(Box::new(named_sampling_error(*inner)))
        }
        other => other,
    }
}

impl SamplingPermit {
    /// Resolve the safe identity for a local failure after this permit was issued.
    /// A caller that did not receive a permit has no such identity.
    pub fn sampling_endpoint_identity(&self) -> Option<SamplingEndpointIdentity> {
        let config = &self.snapshot.config;
        let url = OneShotEndpoint::url(config).ok()?;
        SamplingEndpointIdentity::from_url(config, &url).ok()
    }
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
    #[allow(
        clippy::result_large_err,
        reason = "The public one-shot API returns owned endpoint and context evidence by value."
    )]
    pub async fn complete_once_with_permit(
        &self,
        permit: &SamplingPermit,
        request: impl Into<RequestPayload>,
        max_output_tokens: u32,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<OneShotCompletion, OneShotFailure> {
        let request = request.into();
        let mut trace = RequestTrace::auxiliary(&permit.snapshot.config, &request);
        let result: Result<OneShotCompletion, OneShotFailure> = async {
            let guarded = self
                .guarded
                .as_ref()
                .ok_or(SamplingAccessError::OwnerMismatch)?;

            guarded.validate_submission(permit, &request.provider_scope)?;
            if request.model != permit.scope().model {
                return Err(OneShotSamplingError::Access(SamplingAccessError::ScopeMismatch).into());
            }
            let endpoint = OneShotEndpoint::resolve(&permit.snapshot.config, &request.tool_choice)?;
            let early = |error| endpoint.failure(error, ContextHeadroomEvidence::Unknown);
            if self
                .budget
                .as_ref()
                .is_some_and(|budget| !request.belongs_to(budget))
            {
                return Err(early(OneShotSamplingError::ContentBudget { bytes: 0 }));
            }
            if cancel.is_cancelled() {
                return Err(early(OneShotSamplingError::Cancelled));
            }
            let deadline = tokio::time::Instant::now() + timeout;
            let source = Arc::clone(&guarded.source);
            let permit_probe = permit.clone_for_revalidation();
            let recheck = tokio::task::spawn_blocking(move || source.is_current(&permit_probe));
            let current = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(early(OneShotSamplingError::Cancelled)),
                _ = tokio::time::sleep_until(deadline) => return Err(early(OneShotSamplingError::Timeout)),
                res = recheck => match res {
                    Ok(current) => current,
                    Err(_) => return Err(early(SamplingAccessError::Unavailable.into())),
                },
            };
            if !current {
                return Err(early(SamplingAccessError::AuthRequired.into()));
            }
            let mut config = permit.snapshot.config.clone();
            config.provider_scope = permit.snapshot.replay_scope.clone();
            complete_once_inner_with_deadline(
                &self.client,
                endpoint,
                &config,
                &request,
                max_output_tokens,
                deadline,
                cancel,
                self.budget.clone(),
                &mut trace,
            )
            .await
            .map_err(|failure| *failure)
        }
        .await;
        match &result {
            Ok(completion) => trace.complete(&completion.response),
            Err(failure) => trace.fail_once(&failure.error),
        }
        result
    }

    /// Execute a single bounded one-shot completion on a native sampler.
    /// Guarded samplers reject this path and require [`Self::complete_once_with_permit`].
    #[allow(
        clippy::result_large_err,
        reason = "The public one-shot API returns owned endpoint and context evidence by value."
    )]
    pub async fn complete_once_native(
        &self,
        config: &SamplerConfig,
        request: &ConversationRequest,
        max_output_tokens: u32,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<OneShotCompletion, OneShotFailure> {
        if self.guarded.is_some() {
            return Err(OneShotSamplingError::Access(SamplingAccessError::AuthRequired).into());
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
#[allow(
    clippy::result_large_err,
    reason = "The public one-shot API returns owned endpoint and context evidence by value."
)]
pub async fn complete_once(
    client: impl Into<SamplingHttpClient>,
    config: &SamplerConfig,
    request: &ConversationRequest,
    max_output_tokens: u32,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<OneShotCompletion, OneShotFailure> {
    let mut trace = RequestTrace::auxiliary(config, request);
    let result: Result<OneShotCompletion, OneShotFailure> = async {
        let deadline = tokio::time::Instant::now() + timeout;
        let endpoint = OneShotEndpoint::resolve(config, &request.tool_choice)?;
        let payload = normalized_request_payload(config, request)
            .map_err(|error| endpoint.failure(error, ContextHeadroomEvidence::Unknown))?;
        if matches!(payload.tool_choice, ToolChoice::Named(_)) && payload.model != config.model {
            return Err(endpoint.failure(
                SamplingAccessError::ScopeMismatch.into(),
                ContextHeadroomEvidence::Unknown,
            ));
        }
        let client = client.into();
        complete_once_inner_with_deadline(
            &client,
            endpoint,
            config,
            &payload,
            max_output_tokens,
            deadline,
            cancel,
            None,
            &mut trace,
        )
        .await
        .map_err(|failure| *failure)
    }
    .await;
    match &result {
        Ok(completion) => trace.complete(&completion.response),
        Err(failure) => trace.fail_once(&failure.error),
    }
    result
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
    let mut builder =
        payload
            .try_to_builder()
            .map_err(|err| OneShotSamplingError::ContentBudget {
                bytes: err.requested_bytes,
            })?;
    builder
        .set_route(scope)
        .map_err(|err| OneShotSamplingError::ContentBudget {
            bytes: err.requested_bytes,
        })?;
    Ok(builder.freeze())
}

fn resolve_one_shot_output_budget(
    estimate: crate::RequestTokenEstimate,
    config: &SamplerConfig,
    max_output_tokens: u32,
) -> Result<u32, OneShotSamplingError> {
    let minimum = minimum_output_tokens(config.api_backend);
    let configured_max = if config.max_completion_tokens > 0 {
        max_output_tokens.min(config.max_completion_tokens)
    } else {
        max_output_tokens
    };
    if configured_max < minimum {
        return Err(OneShotSamplingError::OutputLimit {
            available: configured_max,
            minimum,
        });
    }
    if config.context_window == 0 {
        return Ok(configured_max);
    }
    let available = config
        .context_window
        .saturating_sub(estimate.conservative_input_tokens())
        .saturating_sub(REQUEST_TOKEN_SAFETY_MARGIN)
        .min(u64::from(u32::MAX)) as u32;
    if available < minimum {
        return Err(OneShotSamplingError::ContextHeadroom { available, minimum });
    }
    Ok(configured_max.min(available))
}

pub(crate) const MAX_DIAGNOSTIC_ERROR_BODY_BYTES: usize = 64 * 1024;
pub(crate) const ERROR_BODY_GRACE: Duration = Duration::from_millis(200);

pub(crate) enum ErrorBodyAbort {
    Cancelled,
    Timeout,
}

#[allow(clippy::too_many_arguments)]
async fn complete_once_inner_with_deadline(
    client: &SamplingHttpClient,
    endpoint: OneShotEndpoint,
    config: &SamplerConfig,
    request: &RequestPayload,
    max_output_tokens: u32,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    budget: Option<Arc<ContentBudget>>,
    trace: &mut RequestTrace,
) -> Result<OneShotCompletion, Box<OneShotFailure>> {
    let mut headroom = ContextHeadroomEvidence::Unknown;
    let result = async {
        if cancel.is_cancelled() {
            return Err(OneShotSamplingError::Cancelled);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(OneShotSamplingError::Timeout);
        }
        let images = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
            images = crate::ImageBudget::for_payload(request) => images,
        };
        let tokens = resolve_one_shot_output_budget(images.estimate(request), config, max_output_tokens);
        let output_tokens = match &tokens {
            Ok(tokens) => {
                if config.context_window > 0 {
                    headroom = ContextHeadroomEvidence::Sufficient;
                }
                *tokens
            }
            Err(OneShotSamplingError::ContextHeadroom { minimum, .. }) if budget.is_some() => {
                *minimum
            }
            Err(error) => return Err(error.clone()),
        };
        let mut redactor = ErrorRedactor::from_config_for_request(config);
        trace.stage("encode");
        let (body, encode_charges, images) = encode_one_shot_body(
            config,
            request,
            output_tokens,
            deadline,
            cancel,
            budget.as_ref(),
            &redactor,
        )
        .await?;
        trace.encoded(images);
        tokens?;
        trace.stage("auth");
        let headers = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
            resolved = resolve_request_headers_in_dir(
                &config.headers,
                config.header_values,
                config.command_cwd.as_deref(),
            ) => resolved,
        };
        trace.authenticated();
        redactor.add_resolved_headers(&headers);
        let retry_body = (!headers.command_keys.is_empty()).then(|| body.clone());
        let first_attempt = run_single_attempt(
            client,
            &endpoint.url,
            config,
            request,
            body,
            encode_charges,
            deadline,
            cancel,
            budget.clone(),
            &headers,
            &redactor,
            trace,
        )
        .await;
        match first_attempt {
            Err(OneShotSamplingError::Sampling(
                SamplingError::Auth { status: 401 | 403, .. }
                | SamplingError::Api { status: 401 | 403, .. },
            )) if retry_body.is_some() =>
            {
                trace.retry("refresh_auth");
                trace.stage("auth");
                invalidate_header_command_keys(&headers.command_keys);
                let retry_headers = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(OneShotSamplingError::Cancelled),
                    _ = tokio::time::sleep_until(deadline) => return Err(OneShotSamplingError::Timeout),
                    resolved = resolve_request_headers_in_dir(
                        &config.headers,
                        config.header_values,
                        config.command_cwd.as_deref(),
                    ) => resolved,
                };
                trace.authenticated();
                redactor.add_resolved_headers(&retry_headers);
                run_single_attempt(
                    client,
                    &endpoint.url,
                    config,
                    request,
                    retry_body.expect("checked"),
                    Vec::new(),
                    deadline,
                    cancel,
                    budget,
                    &retry_headers,
                    &redactor,
                    trace,
                )
                .await
            }
            other => other,
        }
    }
    .await;
    match result {
        Ok(response) => Ok(OneShotCompletion {
            response,
            endpoint: endpoint.identity,
        }),
        Err(error) => Err(Box::new(endpoint.failure(error, headroom))),
    }
}

async fn encode_one_shot_body(
    config: &SamplerConfig,
    request: &RequestPayload,
    output_tokens: u32,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    budget: Option<&Arc<ContentBudget>>,
    redactor: &ErrorRedactor,
) -> Result<crate::actor::EncodedBody, OneShotSamplingError> {
    if crate::image_prepare::request_has_images(request) {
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
                budget.cloned(),
            ) => res,
        };
        encoded.map_err(|outcome| map_attempt_outcome_error(*outcome, redactor))
    } else {
        encode_body(
            config.api_backend,
            request,
            output_tokens,
            config.include_stream_options,
            true,
            budget.cloned(),
        )
        .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_attempt(
    client: &SamplingHttpClient,
    url: &str,
    config: &SamplerConfig,
    request: &RequestPayload,
    body: serde_json::Value,
    encode_charges: Vec<ContentReservation>,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    budget: Option<Arc<ContentBudget>>,
    headers: &ResolvedRequestHeaders,
    redactor: &ErrorRedactor,
    trace: &mut RequestTrace,
) -> Result<ConversationResponse, OneShotSamplingError> {
    trace.stage("build_http");
    let mut guard = match &request.tool_choice {
        ToolChoice::Named(name) => Some(StructuredResponseGuard::new(config.api_backend, name)),
        _ => None,
    };
    let identified = body.get("prompt_cache_key").is_some();
    let auth_same_origin = crate::client::auth_requires_same_origin_redirect(
        config.auth_scheme,
        config.api_key.as_deref(),
    );
    let requires_same_origin = headers.requires_same_origin_redirect() || auth_same_origin;
    let same_origin_only = identified || requires_same_origin;
    let redirect_scope = if guard.is_some() {
        RedirectScope::FixedEndpoint
    } else {
        RedirectScope::for_request(same_origin_only)
    };
    if (same_origin_only || guard.is_some()) && !client.tracks_redirects() {
        return Err(SamplingError::Config {
            message: if guard.is_some() {
                "named tool requests require shared_sampling_client or SamplingHttpClient::from_builder"
            } else {
                untracked_redirect_client_message(
                    identified,
                    headers.has_dynamic_values,
                    requires_same_origin && !headers.has_dynamic_values,
                )
            }
            .into(),
        }
        .into());
    }
    let builder = client.post(url).json(&body);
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
        res = async {
            trace.sending();
            execute_tracked(client, http, redirect_scope).await
        } => match res {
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
    drop(encode_charges);

    let status = response.status().as_u16();
    trace.headers(status);
    if redirect == RedirectOutcome::Blocked {
        if guard.is_some() {
            return Err(SamplingError::Api {
                status,
                message: "redirect blocked for a named tool request".into(),
                error_code: None,
                should_retry: Some(false),
            }
            .into());
        }
        return Err(blocked_redirect_error(
            status,
            identified,
            headers.has_dynamic_values,
            requires_same_origin && !headers.has_dynamic_values,
        )
        .into());
    }
    if status != 200 {
        let error = build_http_error(response, status, deadline, cancel, guard.is_some()).await?;
        return Err(OneShotSamplingError::Sampling(redactor.error(error)));
    }

    let mut session = StreamSession::new(
        StreamKind::from_backend(config.api_backend),
        config.provider_scope.clone(),
    );
    let mut parser = SseParser::with_strict_utf8(guard.is_some());
    let parse_failure = |err| match err {
        SseParseError::InvalidUtf8 => StructuredResponseFailure::ContractViolation.into(),
        other => OneShotSamplingError::Sampling(redactor.error(map_sse_error(other))),
    };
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
        let events = parser.push(&bytes).map_err(parse_failure)?;
        let batch_bytes: usize = events
            .iter()
            .map(|ev| ev.event.len().saturating_add(ev.raw_data.len()))
            .sum();
        let _batch_held = reserve_sse_copy(budget.as_ref(), batch_bytes)?;
        sync_parser_budget(budget.as_ref(), &mut parser_budget, parser.buffered_bytes())?;
        for ev in events {
            apply_one_shot_event(
                &mut session,
                &mut guard,
                &ev,
                budget.as_ref(),
                redactor,
                trace,
            )?;
            charge_retained_session(
                budget.as_ref(),
                &mut retained_budget,
                &mut charged_retained_bytes,
                session.retained_bytes(),
            )?;
            if session.is_finished() {
                return finish_one_shot_session(session, redactor, guard, &request.tool_choice);
            }
        }
    }

    if let Some(ev) = parser.finish().map_err(parse_failure)? {
        let _held = reserve_sse_copy(
            budget.as_ref(),
            ev.event.len().saturating_add(ev.raw_data.len()),
        )?;
        drop(parser_budget.take());
        apply_one_shot_event(
            &mut session,
            &mut guard,
            &ev,
            budget.as_ref(),
            redactor,
            trace,
        )?;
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
        return finish_one_shot_session(session, redactor, guard, &request.tool_choice);
    }

    if guard.is_some() {
        trace.interrupted(false);
        return Err(StructuredResponseFailure::IncompleteTermination.into());
    }
    let message = session.incomplete_message().to_string();
    Err(OneShotSamplingError::Sampling(
        redactor.error(SamplingError::Transport { message }),
    ))
}

pub(crate) async fn read_error_body_bounded_raw(
    response: reqwest::Response,
    max_bytes: usize,
    body_deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    fail_on_timeout: bool,
) -> Result<String, ErrorBodyAbort> {
    if tokio::time::Instant::now() >= body_deadline {
        return if fail_on_timeout {
            Err(ErrorBodyAbort::Timeout)
        } else {
            Ok(String::new())
        };
    }
    let mut collected = Vec::new();
    let mut stream = response.bytes_stream();
    while collected.len() < max_bytes {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ErrorBodyAbort::Cancelled),
            _ = tokio::time::sleep_until(body_deadline) => {
                if fail_on_timeout {
                    return Err(ErrorBodyAbort::Timeout);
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
                    return Err(ErrorBodyAbort::Timeout);
                }
                break;
            }
        }
    }
    Ok(String::from_utf8_lossy(&collected).into_owned())
}

async fn read_error_body_bounded(
    response: reqwest::Response,
    max_bytes: usize,
    body_deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    fail_on_timeout: bool,
) -> Result<String, OneShotSamplingError> {
    read_error_body_bounded_raw(response, max_bytes, body_deadline, cancel, fail_on_timeout)
        .await
        .map_err(|abort| match abort {
            ErrorBodyAbort::Cancelled => OneShotSamplingError::Cancelled,
            ErrorBodyAbort::Timeout => OneShotSamplingError::Timeout,
        })
}

// The shared retry hint also handles request-body limits and context metadata.
// A provider must report an actual model input overflow to justify a model fallback.
fn named_context_overflow(status: Option<u16>, code: Option<&str>, message: Option<&str>) -> bool {
    let code = code.unwrap_or_default().to_ascii_lowercase();
    if matches!(
        code.as_str(),
        "context_length_exceeded" | "context_window_exceeded" | "model_context_window_exceeded"
    ) {
        return true;
    }
    let msg = message.unwrap_or_default().trim().to_ascii_lowercase();
    let byte_limit = msg.split(|c: char| !c.is_ascii_alphabetic()).any(|word| {
        matches!(
            word,
            "byte" | "bytes" | "kb" | "kib" | "mb" | "mib" | "gb" | "gib"
        )
    }) || msg.contains("request body")
        || msg.contains("payload");
    let size_rejection =
        status == Some(413) || matches!(code.as_str(), "request_too_large" | "payload_too_large");
    if !size_rejection
        && !byte_limit
        && (code == "prompt_too_long"
            || matches!(
                msg.trim_end_matches('.'),
                "prompt too long" | "prompt is too long" | "prompt is too long for this model"
            ))
    {
        return true;
    }
    let statement = msg.trim_end_matches(['.', '!']);
    let limit_in_statement = statement
        .strip_prefix("input exceeds the context window of ")
        .or_else(|| statement.strip_prefix("prompt exceeds the context window of "))
        .and_then(|quantity| {
            quantity
                .strip_suffix(" tokens")
                .or_else(|| quantity.strip_suffix(" token"))
        })
        .and_then(parse_token_number);
    if limit_in_statement.is_some() {
        return true;
    }
    if !byte_limit
        && [
            "input exceeds the context window",
            "prompt exceeds the context window",
            "maximum context length exceeded",
            "context window exceeded",
        ]
        .iter()
        .any(|phrase| {
            msg == *phrase
                || msg
                    .strip_prefix(phrase)
                    .is_some_and(|suffix| suffix.starts_with([':', '.']))
        })
    {
        return true;
    }

    // Compare counts with token units. A bare size error, or a statement
    // advertising a maximum without the actual input size, supplies no evidence.
    let prompt_comparison = msg
        .strip_prefix("prompt too long:")
        .or_else(|| msg.strip_prefix("prompt is too long:"))
        .and_then(|counts| counts.split_once(" tokens > "));
    if let Some((input, maximum)) = prompt_comparison {
        let actual = parse_token_number(input.trim());
        let mut fields = maximum.split_whitespace();
        let limit = fields.next().and_then(parse_token_number);
        if matches!(fields.next(), Some("maximum" | "max" | "tokens"))
            && actual
                .zip(limit)
                .is_some_and(|(actual, limit)| actual > limit)
        {
            return true;
        }
    }
    let token_count = |suffix: &str| -> Option<u64> {
        let (count, unit) = suffix.trim_start().split_once(' ')?;
        let unit = unit.split(|c: char| !c.is_ascii_alphabetic()).next()?;
        matches!(unit, "token" | "tokens")
            .then(|| parse_token_number(count))
            .flatten()
    };
    let Some((_, comparison)) = msg.split_once("maximum context length is ") else {
        return false;
    };
    let Some(limit) = token_count(comparison) else {
        return false;
    };
    ["your messages resulted in ", "you requested "]
        .iter()
        .any(|marker| {
            comparison
                .split_once(marker)
                .and_then(|(_, n)| token_count(n))
                .is_some_and(|n| n > limit)
        })
}

fn parse_token_number(word: &str) -> Option<u64> {
    let mut groups = word.split(',');
    let leading = groups.next()?;
    if !leading.bytes().all(|c| c.is_ascii_digit()) || (word.contains(',') && leading.len() > 3) {
        return None;
    }
    let mut number: u64 = leading.parse().ok()?;
    for group in groups {
        if group.len() != 3 || !group.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        number = number.checked_mul(1000)?.checked_add(group.parse().ok()?)?;
    }
    Some(number)
}

async fn build_http_error(
    response: reqwest::Response,
    status: u16,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
    named: bool,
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
    if named && classify_stream_payload("", normalized.code.as_deref()) == RetryClass::FatalAuth {
        return Ok(SamplingError::Auth {
            status,
            message: "named tool request failed".into(),
        });
    }
    if named
        && (400..500).contains(&status)
        && !matches!(status, 401 | 403)
        && serde_json::from_str::<serde_json::Value>(&body)
            .is_ok_and(|root| explicit_tool_rejection(root.get("error").unwrap_or(&root)))
    {
        return Err(StructuredResponseFailure::ExplicitUnsupported.into());
    }
    let error_code = normalized.code;
    let hint_message = match normalized.message.as_deref() {
        // Only a provider's error fields can establish context insufficiency for
        // a forced tool. Gateways sometimes echo user input alongside the error.
        message if named => message.unwrap_or_default().to_owned(),
        Some(message) if !message.is_empty() => format!("{message}\n{body}"),
        _ => body.clone(),
    };
    let context_overflow = if named {
        named_context_overflow(
            Some(status),
            error_code.as_deref(),
            normalized.message.as_deref(),
        )
    } else {
        is_context_overflow_hint(&hint_message, error_code.as_deref())
    };
    let diagnostic = if named {
        "named tool request failed".to_owned()
    } else {
        diagnostic_provider_body(&body, normalized.message.as_deref(), error_code.as_deref())
    };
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
    let error = to_error(
        class,
        status,
        &diagnostic,
        if named { None } else { error_code },
        should_retry,
    );
    if context_overflow && !error.is_context_overflow_hint() {
        Ok(SamplingError::ContextOverflow(Box::new(error)))
    } else {
        Ok(error)
    }
}

pub(crate) fn charge_retained_session_raw(
    budget: Option<&Arc<ContentBudget>>,
    held: &mut Option<ContentReservation>,
    charged_bytes: &mut usize,
    now_retained_bytes: usize,
) -> Result<(), usize> {
    let delta = now_retained_bytes.saturating_sub(*charged_bytes);
    if delta == 0 {
        return Ok(());
    }
    if let Some(budget) = budget {
        match held {
            None => {
                let res = budget
                    .try_reserve(1, delta)
                    .map_err(|err| err.requested_bytes)?;
                *held = Some(res);
            }
            Some(existing) => {
                let mut more = budget
                    .try_reserve(0, delta)
                    .map_err(|err| err.requested_bytes)?;
                existing
                    .merge_same_owner(&mut more)
                    .map_err(|err| err.requested_bytes)?;
            }
        }
    }
    *charged_bytes = now_retained_bytes;
    Ok(())
}

fn charge_retained_session(
    budget: Option<&Arc<ContentBudget>>,
    held: &mut Option<ContentReservation>,
    charged_bytes: &mut usize,
    now_retained_bytes: usize,
) -> Result<(), OneShotSamplingError> {
    charge_retained_session_raw(budget, held, charged_bytes, now_retained_bytes)
        .map_err(|bytes| OneShotSamplingError::Sampling(SamplingError::BudgetExceeded { bytes }))
}

pub(crate) fn sync_parser_budget_raw(
    budget: Option<&Arc<ContentBudget>>,
    held: &mut Option<ContentReservation>,
    target_bytes: usize,
) -> Result<(), usize> {
    drop(held.take());
    let Some(budget) = budget else {
        return Ok(());
    };
    if target_bytes == 0 {
        return Ok(());
    }
    let res = budget
        .try_reserve(1, target_bytes)
        .map_err(|err| err.requested_bytes)?;
    *held = Some(res);
    Ok(())
}

fn sync_parser_budget(
    budget: Option<&Arc<ContentBudget>>,
    held: &mut Option<ContentReservation>,
    target_bytes: usize,
) -> Result<(), OneShotSamplingError> {
    sync_parser_budget_raw(budget, held, target_bytes)
        .map_err(|bytes| OneShotSamplingError::Sampling(SamplingError::BudgetExceeded { bytes }))
}

pub(crate) fn reserve_sse_copy_raw(
    budget: Option<&Arc<ContentBudget>>,
    bytes: usize,
) -> Result<Option<ContentReservation>, usize> {
    let Some(budget) = budget else {
        return Ok(None);
    };
    budget
        .try_reserve(1, bytes)
        .map(Some)
        .map_err(|err| err.requested_bytes)
}

fn reserve_sse_copy(
    budget: Option<&Arc<ContentBudget>>,
    bytes: usize,
) -> Result<Option<ContentReservation>, OneShotSamplingError> {
    reserve_sse_copy_raw(budget, bytes)
        .map_err(|bytes| OneShotSamplingError::Sampling(SamplingError::BudgetExceeded { bytes }))
}

fn apply_one_shot_event(
    session: &mut StreamSession,
    guard: &mut Option<StructuredResponseGuard<'_>>,
    event: &ParsedSseEvent,
    budget: Option<&Arc<ContentBudget>>,
    redactor: &ErrorRedactor,
    trace: &mut RequestTrace,
) -> Result<(), OneShotSamplingError> {
    if let Some(guard) = guard {
        // A decoded tree is transient and bounded by the raw event size and serde's
        // depth limit. Account conservatively for dense arrays of scalar values.
        let _temporary = reserve_sse_copy(
            budget,
            event
                .raw_data
                .len()
                .saturating_mul(std::mem::size_of::<serde_json::Value>()),
        )?;
        guard.observe(event)?;
        if let StreamSession::Messages(messages) = session {
            let deltas = messages
                .apply_named(event)
                .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?;
            trace.saw_output = messages.saw_output;
            for delta in &deltas {
                trace.delta(delta);
            }
            if messages.stop_reason == Some(protocol::StopReason::ModelContextWindowExceeded) {
                return Err(SamplingError::ContextWindowExceeded.into());
            }
            return Ok(());
        }
    }
    let deltas = session
        .apply(event)
        .map_err(|err| OneShotSamplingError::Sampling(redactor.error(err)))?;
    trace.saw_output = session.saw_output();
    for delta in &deltas {
        trace.delta(delta);
    }
    Ok(())
}

fn finish_one_shot_session(
    session: StreamSession,
    redactor: &ErrorRedactor,
    guard: Option<StructuredResponseGuard<'_>>,
    tool_choice: &ToolChoice,
) -> Result<ConversationResponse, OneShotSamplingError> {
    let mut stream_context = None;
    if let Some(guard) = guard {
        if let Some(fault) = session.fault() {
            let provider = normalize_provider_error(&fault.body);
            // Auth takes precedence even if a gateway also mentions a prompt size.
            if classify_stream_payload("", provider.code.as_deref()) == RetryClass::FatalAuth {
                return Err(SamplingError::Stream {
                    message: "named tool request failed".into(),
                    error_code: Some("authentication_error".into()),
                    should_retry: Some(false),
                }
                .into());
            }
            stream_context = Some(named_context_overflow(
                None,
                provider.code.as_deref(),
                provider.message.as_deref(),
            ));
        } else {
            guard.finish()?;
        }
    }
    match finish_session(session) {
        AttemptOutcome::Success(response) => {
            if let ToolChoice::Named(name) = tool_choice {
                let mut calls = response.items.iter().flat_map(|item| match item {
                    ConversationItem::Assistant(assistant) => assistant.tool_calls.as_slice(),
                    _ => &[],
                });
                let valid_call = calls.next().is_some_and(|call| {
                    call.name == *name
                        && !call.id.is_empty()
                        && call.arguments.trim_start().starts_with('{')
                        && serde_json::from_str::<&serde_json::value::RawValue>(&call.arguments)
                            .is_ok()
                });
                if !valid_call
                    || calls.next().is_some()
                    || response.items.iter().any(|item| match item {
                        ConversationItem::Assistant(a) => !a.content.trim().is_empty(),
                        ConversationItem::Reasoning(_) => false,
                        _ => true,
                    })
                {
                    return Err(StructuredResponseFailure::ContractViolation.into());
                }
            }
            Ok(response)
        }
        AttemptOutcome::Fatal(error @ SamplingError::Stream { .. })
        | AttemptOutcome::Retry {
            final_error: error @ SamplingError::Stream { .. },
            ..
        } if stream_context.is_some() => {
            let safe = named_sampling_error(error);
            if stream_context == Some(true) {
                Err(SamplingError::ContextOverflow(Box::new(safe)).into())
            } else {
                Err(safe.into())
            }
        }
        outcome => Err(map_attempt_outcome_error(outcome, redactor)),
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
