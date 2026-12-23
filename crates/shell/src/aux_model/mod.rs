pub mod approval;
mod approval_response;
pub mod difficulty;
pub mod title;

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use protocol::{
    clamp_thinking_level, ApiBackend, ContentBudget, ConversationRequest, ProviderScope,
    ReasoningRequest, RequestBuilder, RequestTraceContext, Temperature, ThinkingLevel, UserItem,
};
use sampler::{
    shared_sampling_client, ContextHeadroomEvidence, OneShotCompletion, OneShotFailure,
    OneShotSampler, OneShotSamplingError, SamplingAccess, SamplingAccessError,
    SamplingEndpointIdentity, SamplingError, StructuredResponseFailure,
    DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::session::{sampler_config_from_route, RouteSnapshot};

pub use approval::{
    classify_approval, classify_approval_for_session, ApprovalRequestBudget, ApprovalStage,
    ApprovalVerdict, PendingApprovalContext,
};
pub use difficulty::{classify_difficulty, DifficultyLevel};
pub use title::generate_session_title;

pub type MainRouteReader = Arc<dyn Fn() -> RouteSnapshot + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuxModelRole {
    SessionTitle,
    DifficultyClassify,
    ApprovalClassify,
}

impl AuxModelRole {
    fn request_kind(self, contract: AuxResponseContract) -> &'static str {
        match (self, contract) {
            (Self::SessionTitle, _) => "title",
            (Self::DifficultyClassify, _) => "difficulty",
            (Self::ApprovalClassify, AuxResponseContract::Approval(ApprovalStage::Review)) => {
                "approval_review"
            }
            (Self::ApprovalClassify, AuxResponseContract::Approval(ApprovalStage::Main)) => {
                "approval_main"
            }
            (Self::ApprovalClassify, _) => "approval",
        }
    }
}

// Only the built-in client knows when it hands off to the sampler. Keep this
// flag scoped to the future, including concurrent calls on the same router.
tokio::task_local! {
    static IN_PREFLIGHT: Cell<bool>;
}

// Keep the owned public route payload for configuration and existing callers.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SmallModelRoute {
    Unconfigured,
    Available(RouteSnapshot),
    UnavailableInConnection { provider: String, model: String },
}

#[derive(Debug, Clone)]
struct SmallModelSlotState {
    route: SmallModelRoute,
    // Only a route present when configured may recover after a catalog refresh.
    // A connection-level denial must remain unavailable.
    from_catalog: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SmallModelSlot(Arc<std::sync::RwLock<SmallModelSlotState>>);

impl SmallModelSlot {
    pub(crate) fn new(route: SmallModelRoute) -> Self {
        let from_catalog = matches!(route, SmallModelRoute::Available(_));
        Self(Arc::new(std::sync::RwLock::new(SmallModelSlotState {
            route,
            from_catalog,
        })))
    }

    pub(crate) fn get(&self) -> SmallModelRoute {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .route
            .clone()
    }

    pub(crate) fn set(&self, route: SmallModelRoute) {
        let from_catalog = matches!(route, SmallModelRoute::Available(_));
        let mut guard = self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.route = route;
        guard.from_catalog = from_catalog;
    }

    pub(crate) fn sync_catalog_routes(&self, routes: &[RouteSnapshot]) {
        let mut guard = self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (provider, model) = match &guard.route {
            SmallModelRoute::UnavailableInConnection { provider, model } if guard.from_catalog => {
                (provider.clone(), model.clone())
            }
            SmallModelRoute::Unconfigured | SmallModelRoute::UnavailableInConnection { .. } => {
                return
            }
            SmallModelRoute::Available(route) => (route.route_name.clone(), route.model_id.clone()),
        };
        if let Some(updated) = routes
            .iter()
            .find(|route| route.route_name == provider && route.model_id == model)
        {
            guard.route = SmallModelRoute::Available(updated.clone());
        } else {
            guard.route = SmallModelRoute::UnavailableInConnection { provider, model };
        }
    }
}

impl SmallModelRoute {
    pub(crate) fn allows_subagent_grade(&self, access: Option<&dyn SamplingAccess>) -> bool {
        matches!(self, Self::Available(r) if access.is_none_or(|a| a.allows_child_model(&r.route_name,&r.model_id)))
    }
}

/// The response expected by this individual auxiliary request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuxResponseContract {
    Text,
    Approval(ApprovalStage),
}

#[derive(Debug, Clone)]
pub struct AuxCallOptions {
    pub role: AuxModelRole,
    pub response_contract: AuxResponseContract,
    /// Actual First destination; required on Review before sending any input.
    pub review_endpoint: Option<SamplingEndpointIdentity>,
    pub temperature: Option<Temperature>,
    pub thinking_level: Option<ThinkingLevel>,
    pub max_output_tokens: u32,
    pub timeout: Duration,
}

impl AuxCallOptions {
    // Resolve the actual destination lazily. Text, First and Main never need a comparison.
    fn review_endpoint_failure(
        &self,
        resolve_actual: impl FnOnce() -> Option<SamplingEndpointIdentity>,
    ) -> Option<AuxLlmFailure> {
        if self.response_contract != AuxResponseContract::Approval(ApprovalStage::Review) {
            return None;
        }
        let actual = resolve_actual();
        if actual.is_some() && actual == self.review_endpoint {
            return None;
        }
        Some(AuxLlmFailure {
            error: AuxLlmError::ReviewEndpointChanged,
            endpoint: actual,
            context_headroom: ContextHeadroomEvidence::Unknown,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuxLlmError {
    #[error("aux llm request timed out")]
    Timeout,
    #[error("aux llm request exceeded context budget: {0}")]
    ContextExceeded(String),
    #[error("approval review endpoint changed")]
    ReviewEndpointChanged,
    #[error("aux llm request cancelled")]
    Cancelled,
    #[error("aux llm provider unauthorized or disabled: {0}")]
    UnauthorizedOrDisabled(String),
    #[error("output limit of {available} tokens is below minimum {minimum}")]
    OutputLimit { available: u32, minimum: u32 },
    #[error("content budget exceeded: {bytes} bytes")]
    ContentBudget { bytes: usize },
    #[error("{failure}")]
    StructuredResponse { failure: StructuredResponseFailure },
    #[error(transparent)]
    Sampling(SamplingError),
    #[error("aux llm request failed: {0}")]
    RequestFailed(String),
}

/// An auxiliary failure with evidence from the actual sampling attempt.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct AuxLlmFailure {
    pub error: AuxLlmError,
    pub endpoint: Option<SamplingEndpointIdentity>,
    pub context_headroom: ContextHeadroomEvidence,
}

impl From<AuxLlmError> for AuxLlmFailure {
    fn from(error: AuxLlmError) -> Self {
        Self {
            error,
            endpoint: None,
            context_headroom: ContextHeadroomEvidence::Unknown,
        }
    }
}

#[async_trait]
pub trait AuxLlmClient: Send + Sync {
    async fn complete(
        &self,
        route: &RouteSnapshot,
        request: ConversationRequest,
        options: &AuxCallOptions,
        cancel: &CancellationToken,
    ) -> Result<OneShotCompletion, AuxLlmFailure>;
}

pub struct SamplerAuxClient {
    sampler: Arc<OneShotSampler>,
    content_budget: Option<Arc<ContentBudget>>,
}

impl SamplerAuxClient {
    pub fn native() -> Self {
        Self {
            sampler: Arc::new(OneShotSampler::native(shared_sampling_client())),
            content_budget: None,
        }
    }

    pub fn guarded(
        access: Arc<dyn SamplingAccess>,
        content_budget: Option<Arc<ContentBudget>>,
    ) -> Self {
        Self {
            sampler: Arc::new(OneShotSampler::guarded(
                shared_sampling_client(),
                access,
                content_budget.clone(),
            )),
            content_budget,
        }
    }

    pub fn new(
        sampling_access: Option<Arc<dyn SamplingAccess>>,
        content_budget: Option<Arc<ContentBudget>>,
    ) -> Self {
        match sampling_access {
            Some(access) => Self::guarded(access, content_budget),
            None => Self::native(),
        }
    }

    pub fn from_sampler(
        sampler: OneShotSampler,
        content_budget: Option<Arc<ContentBudget>>,
    ) -> Self {
        Self {
            sampler: Arc::new(sampler),
            content_budget,
        }
    }
}

fn stamp_aux_cache(request: &mut ConversationRequest, backend: ApiBackend, enabled: bool) {
    request.prompt_cache_key = None;
    request.prompt_cache_session_id = None;
    request.prompt_cache_options = Some(protocol::PromptCacheWireOptions {
        enabled,
        send_prompt_cache_key: false,
        apply_messages_cache_control: enabled && backend == ApiBackend::Messages,
        openai_breakpoints: None,
    });
}

#[async_trait]
impl AuxLlmClient for SamplerAuxClient {
    async fn complete(
        &self,
        route: &RouteSnapshot,
        mut request: ConversationRequest,
        options: &AuxCallOptions,
        cancel: &CancellationToken,
    ) -> Result<OneShotCompletion, AuxLlmFailure> {
        let _ = IN_PREFLIGHT.try_with(|flag| flag.set(true));
        if cancel.is_cancelled() {
            return Err(AuxLlmError::Cancelled.into());
        }

        let deadline = Instant::now() + options.timeout;
        apply_options_to_request(route, &mut request, options);

        if self.sampler.is_guarded() {
            let provider_id = route.route_name.trim();
            let model_id = if !route.model_id.trim().is_empty() {
                route.model_id.trim()
            } else {
                route.endpoint.model.trim()
            };
            if provider_id.is_empty() || model_id.is_empty() {
                return Err(AuxLlmError::UnauthorizedOrDisabled(
                    "missing provider or model id for guarded aux sampling".into(),
                )
                .into());
            }
            let scope = ProviderScope::new(route.endpoint.api_backend, provider_id, model_id);
            let sampler = Arc::clone(&self.sampler);
            let permit = {
                let begin_handle = tokio::task::spawn_blocking(move || sampler.begin_turn(&scope));
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AuxLlmError::Cancelled.into()),
                    res = tokio::time::timeout_at(deadline, begin_handle) => match res {
                        Err(_elapsed) => return Err(AuxLlmError::Timeout.into()),
                        Ok(Err(join_err)) => {
                            return Err(AuxLlmError::RequestFailed(format!(
                                "aux sampling authorization failed: {join_err}"
                            )).into());
                        }
                        Ok(Ok(Err(access_err))) => return Err(map_access_error(access_err).into()),
                        Ok(Ok(Ok(permit))) => permit,
                    },
                }
            };

            let named = matches!(options.response_contract, AuxResponseContract::Approval(_))
                || matches!(request.tool_choice, protocol::ToolChoice::Named(_));
            let local_failure = |error| AuxLlmFailure {
                error,
                endpoint: if named {
                    permit.sampling_endpoint_identity()
                } else {
                    None
                },
                context_headroom: ContextHeadroomEvidence::Unknown,
            };
            if cancel.is_cancelled() {
                return Err(local_failure(AuxLlmError::Cancelled));
            }

            if let Some(failure) =
                options.review_endpoint_failure(|| permit.sampling_endpoint_identity())
            {
                return Err(failure);
            }

            stamp_aux_cache(
                &mut request,
                permit.replay_scope().backend,
                permit.prompt_cache_policy().enabled,
            );
            let mut builder = RequestBuilder::adopt(request, self.content_budget.as_ref())
                .map_err(|err| {
                    local_failure(AuxLlmError::ContentBudget {
                        bytes: err.requested_bytes,
                    })
                })?;
            builder.set_route(permit.replay_scope()).map_err(|err| {
                local_failure(AuxLlmError::ContentBudget {
                    bytes: err.requested_bytes,
                })
            })?;
            if matches!(options.response_contract, AuxResponseContract::Approval(_)) {
                builder
                    .set_tool_choice(&protocol::ToolChoice::Named(
                        approval_response::RESPONSE_TOOL.into(),
                    ))
                    .map_err(|err| {
                        local_failure(AuxLlmError::ContentBudget {
                            bytes: err.requested_bytes,
                        })
                    })?;
                builder.set_parallel_tool_calls(Some(false));
            }
            let payload = builder.freeze();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(local_failure(AuxLlmError::Timeout));
            }

            let _ = IN_PREFLIGHT.try_with(|flag| flag.set(false));
            self.sampler
                .complete_once_with_permit(
                    &permit,
                    payload,
                    options.max_output_tokens,
                    remaining,
                    cancel,
                )
                .await
                .map_err(map_one_shot_error)
        } else {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AuxLlmError::Timeout.into());
            }
            let config = sampler_config_from_route(route, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT)
                .map_err(AuxLlmError::RequestFailed)?;
            request.provider_scope = config.provider_scope.clone();
            request.model = config.model.clone();

            if matches!(options.response_contract, AuxResponseContract::Approval(_)) {
                request.tool_choice =
                    protocol::ToolChoice::Named(approval_response::RESPONSE_TOOL.into());
                request.parallel_tool_calls = Some(false);
            }

            if let Some(failure) = options.review_endpoint_failure(|| {
                let url = sampler::endpoint_url(
                    &config.base_url,
                    config.api_backend.path(),
                    &config.query_params,
                )
                .ok()?;
                SamplingEndpointIdentity::from_url(&config, &url).ok()
            }) {
                return Err(failure);
            }

            let _ = IN_PREFLIGHT.try_with(|flag| flag.set(false));
            sampler::complete_once(
                self.sampler.client(),
                &config,
                &request,
                options.max_output_tokens,
                remaining,
                cancel,
            )
            .await
            .map_err(map_one_shot_error)
        }
    }
}

struct UnavailableAuxClient;

#[async_trait]
impl AuxLlmClient for UnavailableAuxClient {
    async fn complete(
        &self,
        _route: &RouteSnapshot,
        _request: ConversationRequest,
        _options: &AuxCallOptions,
        cancel: &CancellationToken,
    ) -> Result<OneShotCompletion, AuxLlmFailure> {
        if cancel.is_cancelled() {
            return Err(AuxLlmError::Cancelled.into());
        }
        Err(AuxLlmError::UnauthorizedOrDisabled(
            "aux model unavailable in idle or test context".into(),
        )
        .into())
    }
}

/// Shared by one root and its native descendants. Before the first refresh,
/// each endpoint already carries the effective policy from its startup source.
#[derive(Clone, Default)]
pub(crate) struct RootPromptCacheSwitch(Arc<std::sync::Mutex<Option<bool>>>);

impl RootPromptCacheSwitch {
    pub(crate) fn current(&self) -> Option<bool> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn publish(&self, enabled: bool) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(enabled);
    }
}

#[derive(Clone)]
pub struct AuxModelRouter {
    trace: RequestTraceContext,
    current_turn_id: Option<Arc<Mutex<Option<String>>>>,
    pub(crate) root_cache_switch: RootPromptCacheSwitch,
    small_model: SmallModelSlot,
    main_route: MainRouteReader,
    live_slot: Option<Arc<std::sync::Mutex<RouteSnapshot>>>,
    sampling_access: Option<Arc<dyn SamplingAccess>>,
    content_budget: Option<Arc<ContentBudget>>,
    disabled_providers: Option<Arc<crate::session::DisabledProviderReader>>,
    client: Arc<dyn AuxLlmClient>,
}

const MIN_REASONING_AUX_OUTPUT_TOKENS: u32 = 512;

impl AuxModelRouter {
    pub fn new(
        small_model: SmallModelRoute,
        main_route: MainRouteReader,
        sampling_access: Option<Arc<dyn SamplingAccess>>,
        content_budget: Option<Arc<ContentBudget>>,
        client: Arc<dyn AuxLlmClient>,
    ) -> Self {
        Self {
            trace: RequestTraceContext::default(),
            current_turn_id: None,
            root_cache_switch: RootPromptCacheSwitch::default(),
            small_model: SmallModelSlot::new(small_model),
            main_route,
            live_slot: None,
            sampling_access,
            content_budget,
            disabled_providers: None,
            client,
        }
    }

    pub(crate) fn bind_session(
        &mut self,
        session_id: &str,
        correlation: Option<&crate::session::AgentEventCorrelation>,
        current_turn_id: Arc<Mutex<Option<String>>>,
    ) {
        self.trace.session_id = session_id.to_owned();
        self.trace.parent_session_id = correlation.and_then(|c| c.parent_session_id.clone());
        self.trace.tool_call_id = correlation.and_then(|c| c.tool_call_id.clone());
        self.current_turn_id = Some(current_turn_id);
    }

    // Snapshot before spawning a title task or starting a multi-stage approval.
    // The shared router must never acquire an individual tool's call ID.
    pub(crate) fn for_turn(
        &self,
        ctx: &crate::session::TurnCtx,
        tool_call_id: Option<&str>,
    ) -> Self {
        let mut router = self.clone();
        router.current_turn_id = None;
        router.trace.session_id = ctx.executor_session_id.clone();
        router.trace.turn_id = ctx.trace_turn_id();
        router.trace.history_epoch = Some(ctx.events.history_epoch());
        if let Some(correlation) = &ctx.event_correlation {
            router
                .trace
                .parent_session_id
                .clone_from(&correlation.parent_session_id);
            router
                .trace
                .tool_call_id
                .clone_from(&correlation.tool_call_id);
        }
        if let Some(id) = tool_call_id {
            router.trace.tool_call_id = Some(id.to_owned());
        }
        router
    }

    fn request_trace(&self, request_kind: &'static str) -> RequestTraceContext {
        let mut trace = self.trace.clone();
        if let Some(slot) = &self.current_turn_id {
            trace.turn_id = slot.lock().ok().and_then(|id| id.clone());
        }
        trace.request_kind = request_kind;
        trace
    }

    fn warn_preflight(&self, options: &AuxCallOptions, error: &AuxLlmError) {
        // The approval classifier already reports stage failures with endpoint evidence.
        if matches!(options.response_contract, AuxResponseContract::Approval(_)) {
            return;
        }
        let error_kind = match error {
            AuxLlmError::Cancelled => return,
            AuxLlmError::Timeout => "timeout",
            AuxLlmError::UnauthorizedOrDisabled(_) => "auth",
            AuxLlmError::ContentBudget { .. } => "content_budget",
            AuxLlmError::ReviewEndpointChanged => "review_endpoint_changed",
            _ => "request",
        };
        let trace = self.request_trace(options.role.request_kind(options.response_contract));
        tracing::warn!(
            target: "tandrio::aux_model",
            kind = "aux_preflight_failed", request_kind = trace.request_kind, error_kind,
            session_id = diagnostic_id(&trace.session_id),
            parent_session_id = trace.parent_session_id.as_deref().and_then(diagnostic_id),
            turn_id = trace.turn_id.as_deref().and_then(diagnostic_id),
            tool_call_id = trace.tool_call_id.as_deref().and_then(diagnostic_id),
            epoch = trace.history_epoch,
        );
    }

    pub fn with_live_slot(mut self, slot: Arc<std::sync::Mutex<RouteSnapshot>>) -> Self {
        self.live_slot = Some(slot);
        self
    }

    pub fn with_disabled_providers(
        mut self,
        providers: Arc<crate::session::DisabledProviderReader>,
    ) -> Self {
        self.disabled_providers = Some(providers);
        self
    }

    pub fn is_provider_disabled(&self, provider: &str) -> bool {
        let Some(reader) = &self.disabled_providers else {
            return false;
        };
        let mut disabled = false;
        reader(&mut |set| {
            disabled = set.contains(provider);
        });
        disabled
    }

    pub fn sync_live_slot(&self, snapshot: &RouteSnapshot) {
        if let Some(slot) = &self.live_slot {
            let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
            *guard = snapshot.clone();
        }
    }

    pub(crate) fn unavailable_stub() -> Self {
        let fallback = RouteSnapshot {
            route_name: "stub".into(),
            model_id: "unavailable".into(),
            endpoint: sampler::EndpointUpdate {
                base_url: String::new(),
                api_key: None,
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: protocol::AuthScheme::None,
                headers: Vec::new(),
                header_values: Default::default(),
                command_cwd: None,
                query_params: Vec::new(),
                model: "unavailable".into(),
                context_window: 0,
                max_completion_tokens: 0,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: false,
                accepts_images: false,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: false,
            },
            reasoning: false,
            startup_thinking: None,
            thinking_map: std::collections::BTreeMap::new(),
            parallel_tool_calls: None,
        };
        let slot = Arc::new(std::sync::Mutex::new(fallback.clone()));
        Self::new(
            SmallModelRoute::UnavailableInConnection {
                provider: "stub".into(),
                model: "unavailable".into(),
            },
            Arc::new(move || fallback.clone()),
            None,
            None,
            Arc::new(UnavailableAuxClient),
        )
        .with_live_slot(slot)
    }

    pub fn with_sampler(
        small_model: SmallModelRoute,
        main_route: MainRouteReader,
        sampling_access: Option<Arc<dyn SamplingAccess>>,
        content_budget: Option<Arc<ContentBudget>>,
    ) -> Self {
        let client: Arc<dyn AuxLlmClient> = Arc::new(SamplerAuxClient::new(
            sampling_access.clone(),
            content_budget.clone(),
        ));
        Self::new(
            small_model,
            main_route,
            sampling_access,
            content_budget,
            client,
        )
    }

    pub fn sync_catalog_routes(&self, routes: &[RouteSnapshot]) {
        self.small_model.sync_catalog_routes(routes);
    }

    pub fn set_small_model(&self, small_model: SmallModelRoute) {
        self.small_model.set(small_model);
    }

    pub(crate) fn small_model_slot(&self) -> SmallModelSlot {
        self.small_model.clone()
    }

    pub fn small_model(&self) -> SmallModelRoute {
        self.small_model.get()
    }

    pub fn main_route(&self) -> RouteSnapshot {
        if let Some(slot) = &self.live_slot {
            return slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
        }
        (self.main_route)()
    }

    pub fn sampling_access(&self) -> Option<&Arc<dyn SamplingAccess>> {
        self.sampling_access.as_ref()
    }

    pub fn content_budget(&self) -> Option<&Arc<ContentBudget>> {
        self.content_budget.as_ref()
    }

    pub fn resolve_route(&self, role: AuxModelRole) -> Result<(RouteSnapshot, bool), AuxLlmError> {
        let small_model = self.small_model();
        match small_model {
            SmallModelRoute::Unconfigured => {
                if role == AuxModelRole::SessionTitle {
                    return Err(AuxLlmError::UnauthorizedOrDisabled(
                        "small_model is not configured for session title generation".into(),
                    ));
                }
                let main = self.main_route();
                if self.is_provider_disabled(&main.route_name) {
                    return Err(AuxLlmError::UnauthorizedOrDisabled(format!(
                        "provider {} is disabled in current connection",
                        main.route_name
                    )));
                }
                Ok((main, false))
            }
            SmallModelRoute::Available(small) => {
                if self.is_provider_disabled(&small.route_name) {
                    return Err(AuxLlmError::UnauthorizedOrDisabled(format!(
                        "small_model {}/{} is disabled in current connection",
                        small.route_name, small.model_id
                    )));
                }
                let main = self.main_route();
                let distinct = !routes_match(&small, &main);
                Ok((small, distinct))
            }
            SmallModelRoute::UnavailableInConnection { provider, model } => {
                Err(AuxLlmError::UnauthorizedOrDisabled(format!(
                    "small_model {provider}/{model} is unavailable in current connection"
                )))
            }
        }
    }

    #[allow(
        clippy::result_large_err,
        reason = "Match the AuxLlmClient contract and preserve owned failure evidence for callers."
    )]
    pub async fn complete(
        &self,
        role: AuxModelRole,
        items: Vec<protocol::ConversationItem>,
        options: &AuxCallOptions,
        cancel: &CancellationToken,
    ) -> Result<(OneShotCompletion, bool), AuxLlmFailure> {
        let (route, distinct) = self
            .resolve_route(role)
            .inspect_err(|error| self.warn_preflight(options, error))?;
        let resp = self
            .complete_on_route(&route, items, options, cancel)
            .await?;
        Ok((resp, distinct))
    }

    #[allow(
        clippy::result_large_err,
        reason = "Match the AuxLlmClient contract and preserve owned failure evidence for callers."
    )]
    pub async fn complete_on_route(
        &self,
        route: &RouteSnapshot,
        items: Vec<protocol::ConversationItem>,
        options: &AuxCallOptions,
        cancel: &CancellationToken,
    ) -> Result<OneShotCompletion, AuxLlmFailure> {
        if cancel.is_cancelled() {
            return Err(AuxLlmError::Cancelled.into());
        }
        if self.is_provider_disabled(&route.route_name) {
            let error = AuxLlmError::UnauthorizedOrDisabled(format!(
                "provider {} is disabled in current connection",
                route.route_name
            ));
            self.warn_preflight(options, &error);
            return Err(error.into());
        }
        // Bind the gate when this call starts. A classifier may have selected
        // its route earlier. Guarded calls take their policy from their permit.
        let mut gated;
        let route = if let Some(global) = self.root_cache_switch.current() {
            gated = route.clone();
            gated.endpoint.apply_prompt_cache_switch(global);
            &gated
        } else {
            route
        };
        let scope = provider_scope_for_route(route);
        let tools = match options.response_contract {
            AuxResponseContract::Text => Vec::new(),
            AuxResponseContract::Approval(stage) => {
                vec![approval_response::approval_response_tool(stage)]
            }
        };
        let mut request = ConversationRequest::new(scope, items, tools);
        stamp_aux_cache(
            &mut request,
            route.endpoint.api_backend,
            route.endpoint.prompt_cache.enabled,
        );
        let mut effective_options = options.clone();
        apply_options_to_request(route, &mut request, &effective_options);
        let reasoning_active = matches!(
            &request.reasoning,
            ReasoningRequest::MessagesAdaptive { .. }
        ) || matches!(&request.reasoning, ReasoningRequest::Effort(e) if !e.eq_ignore_ascii_case("none"));
        if options.response_contract == AuxResponseContract::Text
            && reasoning_active
            && effective_options.max_output_tokens < MIN_REASONING_AUX_OUTPUT_TOKENS
        {
            let raised = if route.endpoint.max_completion_tokens > 0 {
                MIN_REASONING_AUX_OUTPUT_TOKENS.min(route.endpoint.max_completion_tokens)
            } else {
                MIN_REASONING_AUX_OUTPUT_TOKENS
            };
            effective_options.max_output_tokens = effective_options.max_output_tokens.max(raised);
        }
        let trace = self.request_trace(options.role.request_kind(options.response_contract));
        let complete = self
            .client
            .complete(route, request, &effective_options, cancel);
        IN_PREFLIGHT
            .scope(Cell::new(false), async {
                sampler::with_request_trace(trace, complete)
                    .await
                    .inspect_err(|failure| {
                        if IN_PREFLIGHT.try_with(Cell::get).unwrap_or(false) {
                            self.warn_preflight(options, &failure.error);
                        }
                    })
            })
            .await
    }
}

fn diagnostic_id(id: &str) -> Option<&str> {
    (!id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)).then_some(id)
}

fn routes_match(a: &RouteSnapshot, b: &RouteSnapshot) -> bool {
    a.route_name == b.route_name
        && a.model_id == b.model_id
        && a.endpoint.model == b.endpoint.model
        && a.endpoint.api_backend == b.endpoint.api_backend
        && a.endpoint.base_url == b.endpoint.base_url
}

pub(crate) fn provider_scope_for_route(route: &RouteSnapshot) -> ProviderScope {
    let provider_id = if route.route_name.trim().is_empty() {
        "default"
    } else {
        route.route_name.trim()
    };
    let model = if !route.model_id.trim().is_empty() {
        route.model_id.trim()
    } else if !route.endpoint.model.trim().is_empty() {
        route.endpoint.model.trim()
    } else {
        "unknown"
    };
    ProviderScope::new(route.endpoint.api_backend, provider_id, model)
}

fn apply_options_to_request(
    route: &RouteSnapshot,
    request: &mut ConversationRequest,
    options: &AuxCallOptions,
) {
    if request.temperature.is_none() {
        if let Some(temperature) = options.temperature {
            request.temperature = Some(temperature);
        }
    }
    if matches!(request.reasoning, ReasoningRequest::Omit) {
        let approval_off = options.role == AuxModelRole::ApprovalClassify
            && options.thinking_level == Some(ThinkingLevel::Off)
            && route.reasoning;
        request.reasoning = if approval_off && route.endpoint.api_backend == ApiBackend::Messages {
            ReasoningRequest::MessagesDisabled
        } else if approval_off && !route.thinking_map.contains_key(&ThinkingLevel::Off) {
            // An unsupported Off level must not clamp upward to active reasoning.
            ReasoningRequest::Omit
        } else {
            resolve_reasoning_request(route, options.thinking_level)
        };
    }
}

pub(crate) fn resolve_reasoning_request(
    route: &RouteSnapshot,
    requested: Option<ThinkingLevel>,
) -> ReasoningRequest {
    if !route.reasoning {
        return ReasoningRequest::Omit;
    }
    let Some(requested) = requested else {
        return ReasoningRequest::Omit;
    };
    let available: Vec<ThinkingLevel> = route.thinking_map.keys().copied().collect();
    let Some(clamped) = clamp_thinking_level(requested, &available) else {
        return ReasoningRequest::Omit;
    };
    let Some(effort) = route.thinking_map.get(&clamped) else {
        return ReasoningRequest::Omit;
    };
    if route.endpoint.api_backend == ApiBackend::Messages {
        if clamped == ThinkingLevel::Off {
            ReasoningRequest::MessagesDisabled
        } else {
            ReasoningRequest::MessagesAdaptive {
                effort: effort.clone(),
            }
        }
    } else {
        ReasoningRequest::Effort(effort.clone())
    }
}

fn map_access_error(err: SamplingAccessError) -> AuxLlmError {
    match err {
        SamplingAccessError::AuthRequired
        | SamplingAccessError::Unavailable
        | SamplingAccessError::OwnerMismatch
        | SamplingAccessError::ExecutorMismatch
        | SamplingAccessError::ScopeMismatch => {
            AuxLlmError::UnauthorizedOrDisabled(err.to_string())
        }
        SamplingAccessError::ContentBudgetExceeded => AuxLlmError::ContentBudget { bytes: 0 },
    }
}

fn map_one_shot_error(failure: OneShotFailure) -> AuxLlmFailure {
    let error = match failure.error {
        OneShotSamplingError::Timeout => AuxLlmError::Timeout,
        OneShotSamplingError::Cancelled => AuxLlmError::Cancelled,
        OneShotSamplingError::Access(access) => map_access_error(access),
        error @ OneShotSamplingError::ContextHeadroom { .. } => {
            AuxLlmError::ContextExceeded(error.to_string())
        }
        OneShotSamplingError::OutputLimit { available, minimum } => {
            AuxLlmError::OutputLimit { available, minimum }
        }
        OneShotSamplingError::ContentBudget { bytes } => AuxLlmError::ContentBudget { bytes },
        OneShotSamplingError::StructuredResponse { failure } => {
            AuxLlmError::StructuredResponse { failure }
        }
        OneShotSamplingError::Sampling(error) => match error {
            SamplingError::Auth { .. } => AuxLlmError::UnauthorizedOrDisabled(error.to_string()),
            SamplingError::Stream { ref error_code, .. }
                if failure.endpoint.is_some()
                    && error_code.as_deref() == Some("authentication_error") =>
            {
                AuxLlmError::UnauthorizedOrDisabled(error.to_string())
            }
            SamplingError::Cancelled => AuxLlmError::Cancelled,
            overflow if overflow.is_context_overflow_hint() => {
                AuxLlmError::ContextExceeded(overflow.to_string())
            }
            other => AuxLlmError::Sampling(other),
        },
    };
    AuxLlmFailure {
        error,
        endpoint: failure.endpoint,
        context_headroom: failure.context_headroom,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExtractedUserText {
    Text(String),
    Empty,
    Unavailable,
}

pub(crate) fn extract_user_text_status_with_store(
    user: &UserItem,
    client_store: Option<&chat::ClientContentStore>,
) -> ExtractedUserText {
    if let Some(skill) = &user.skill_invocation {
        return extract_skill_user_text(skill)
            .map_or(ExtractedUserText::Empty, ExtractedUserText::Text);
    }
    if let Some(authored) = &user.user_authored_text {
        return if !authored.trim().is_empty() {
            ExtractedUserText::Text(authored.clone())
        } else {
            ExtractedUserText::Empty
        };
    }
    if let Some(meta) = &user.client_message {
        // Legacy ACP items have `client_message: Some` and `user_authored_text: None`.
        // Their `content` field mixes user text with embedded resources; never fall back to it.
        let Some(text) =
            client_store.and_then(|store| store.load_user_text_sync(&meta.content_ref).ok())
        else {
            return ExtractedUserText::Unavailable;
        };
        return text.map_or(ExtractedUserText::Empty, ExtractedUserText::Text);
    }
    let text = strip_attached_file_blocks(&user.content);
    if !text.trim().is_empty() {
        ExtractedUserText::Text(text)
    } else {
        ExtractedUserText::Empty
    }
}

pub(crate) fn extract_user_text_source_with_store(
    user: &UserItem,
    client_store: Option<&chat::ClientContentStore>,
) -> Option<String> {
    match extract_user_text_status_with_store(user, client_store) {
        ExtractedUserText::Text(text) => Some(text),
        ExtractedUserText::Empty | ExtractedUserText::Unavailable => None,
    }
}

pub(crate) fn strip_attached_file_blocks(raw: &str) -> String {
    const OPEN_PREFIX: &str = "<attached_file";
    const CLOSE: &str = "</attached_file>";
    let lower = raw.to_ascii_lowercase();
    let mut offset = 0usize;
    let mut out = String::with_capacity(raw.len());
    while offset < raw.len() {
        let Some(rel_start) = lower[offset..].find(OPEN_PREFIX) else {
            out.push_str(&raw[offset..]);
            break;
        };
        let start = offset + rel_start;
        let after_prefix_idx = start + OPEN_PREFIX.len();
        let after_prefix = &lower[after_prefix_idx..];
        let is_tag_start =
            after_prefix.starts_with('>') || after_prefix.starts_with(char::is_whitespace);
        if !is_tag_start {
            out.push_str(&raw[offset..after_prefix_idx]);
            offset = after_prefix_idx;
            continue;
        }
        out.push_str(&raw[offset..start]);
        if let Some(rel_end) = lower[after_prefix_idx..].rfind(CLOSE) {
            offset = after_prefix_idx + rel_end + CLOSE.len();
        } else {
            break;
        }
    }
    out
}

fn extract_skill_user_text(skill: &protocol::SkillInvocationDisplay) -> Option<String> {
    let orig = skill.original_input.trim();
    let name = skill.name.trim();
    if !orig.is_empty() {
        if !name.is_empty() && !orig.contains(name) {
            return Some(format!("[skill: {name}] {orig}"));
        }
        return Some(skill.original_input.clone());
    }
    if !name.is_empty() {
        return Some(format!("/{name}"));
    }
    None
}

pub(crate) fn extract_user_text_parts(
    content: &str,
    skill_invocation: Option<&protocol::SkillInvocationDisplay>,
    user_authored_text: Option<&str>,
) -> Option<String> {
    if let Some(skill) = skill_invocation {
        return extract_skill_user_text(skill);
    }
    if let Some(authored) = user_authored_text {
        if !authored.trim().is_empty() {
            return Some(authored.to_string());
        }
        return None;
    }
    if !content.trim().is_empty() {
        return Some(content.to_string());
    }
    None
}

pub(crate) fn strip_markdown_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    if let Some(newline_idx) = rest.find('\n') {
        let after_header = &rest[newline_idx + 1..];
        if let Some(inner) = after_header.trim_end().strip_suffix("```") {
            return inner.trim();
        }
        return trimmed;
    }
    if let Some(inner) = rest.trim_end().strip_suffix("```") {
        let inner = inner.trim();
        let without_lang = inner
            .strip_prefix("json")
            .map(str::trim_start)
            .unwrap_or(inner);
        return without_lang;
    }
    trimmed
}

pub(crate) fn char_boundary_index(s: &str, max_chars: usize) -> usize {
    s.char_indices()
        .nth(max_chars)
        .map_or(s.len(), |(idx, _)| idx)
}

pub(crate) fn strip_terminal_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if let Some(&next) = chars.peek() {
                if next == '[' {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                    continue;
                } else if next == ']' {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
            }
            continue;
        }
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn strip_system_reminder_blocks(raw: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let lower = raw.to_ascii_lowercase();
    let mut offset = 0usize;
    let mut out = String::with_capacity(raw.len());
    while offset < raw.len() {
        let Some(rel_start) = lower[offset..].find(OPEN) else {
            out.push_str(&raw[offset..]);
            break;
        };
        let start = offset + rel_start;
        out.push_str(&raw[offset..start]);
        let after_open_idx = start + OPEN.len();
        if let Some(rel_end) = lower[after_open_idx..].find(CLOSE) {
            offset = after_open_idx + rel_end + CLOSE.len();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod trace_tests {
    use super::*;

    #[test]
    fn child_request_keeps_its_session_and_snapshots_the_active_turn() {
        let mut router = AuxModelRouter::unavailable_stub();
        let turn = Arc::new(Mutex::new(Some("turn-1".to_owned())));
        let child = crate::session::AgentEventCorrelation {
            session_id: "child".into(),
            parent_session_id: Some("parent".into()),
            root_session_id: "root".into(),
            tool_call_id: Some("spawn".into()),
            ..Default::default()
        };
        router.bind_session("child", Some(&child), Arc::clone(&turn));
        let title = router
            .request_trace(AuxModelRole::SessionTitle.request_kind(AuxResponseContract::Text));
        *turn.lock().unwrap() = Some("turn-2".to_owned());
        let difficulty = router.request_trace(
            AuxModelRole::DifficultyClassify.request_kind(AuxResponseContract::Text),
        );
        assert_eq!(title.session_id, "child");
        assert_eq!(title.parent_session_id.as_deref(), Some("parent"));
        assert_eq!(title.tool_call_id.as_deref(), Some("spawn"));
        assert_eq!(title.turn_id.as_deref(), Some("turn-1"));
        assert_eq!(title.request_kind, "title");
        assert_eq!(difficulty.turn_id.as_deref(), Some("turn-2"));
        assert_eq!(difficulty.request_kind, "difficulty");
    }

    #[test]
    fn approval_traces_distinguish_review_and_main_fallback() {
        for (stage, kind) in [
            (ApprovalStage::First, "approval"),
            (ApprovalStage::Review, "approval_review"),
            (ApprovalStage::Main, "approval_main"),
        ] {
            assert_eq!(
                AuxModelRole::ApprovalClassify.request_kind(AuxResponseContract::Approval(stage)),
                kind
            );
        }
    }
}
