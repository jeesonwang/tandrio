#[cfg(feature = "test-util")]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use protocol::{ApiBackend, AuthScheme, ConversationRequest, ProviderScope, RequestPayload};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::access::{
    GuardedAccess, PermitSnapshot, SamplingAccess, SamplingAccessError, SamplingPermit,
};
use crate::actor;
use crate::budget::{estimate_request_token_budget, RequestTokenEstimate};
use crate::client::{sampling_client, SamplingHttpClient};
use crate::config::{
    SamplerConfig, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_MAX_COMPLETION_TOKENS,
};
use crate::delivery::SamplingSink;
use crate::events::SamplingEvent;
use crate::messages_cache::CacheLimit;

/// Per-turn sampling authority. Native and guarded are explicit; neither is `Option`.
pub enum TurnSampling {
    Native,
    Guarded(SamplingPermit),
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointUpdateFailure {
    #[error("{0}")]
    Rejected(String),
    #[error("sampler channel closed")]
    Unconfirmed,
}

/// Absolute endpoint replacement. Omitted model windows are already resolved to
/// the built-in defaults with their override flags cleared.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointUpdate {
    pub base_url: String,
    pub api_key: Option<String>,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
    pub headers: Vec<(String, String)>,
    pub header_values: crate::headers::HeaderValues,
    pub command_cwd: Option<std::path::PathBuf>,
    pub query_params: Vec<(String, String)>,
    pub model: String,
    pub context_window: u64,
    pub max_completion_tokens: u32,
    pub context_window_overridden: bool,
    pub max_completion_tokens_overridden: bool,
    pub parallel_tool_calls: Option<bool>,
    pub parallel_tool_calls_overridden: bool,
    pub model_discovery: bool,
    pub models_url: Option<String>,
    pub models_inherit_request_config: bool,
    pub prompt_cache: protocol::PromptCachePolicy,
    pub prompt_cache_overrides: protocol::PromptCacheOverrides,
    pub include_stream_options: bool,
    pub accepts_images: bool,
}

impl std::fmt::Debug for EndpointUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EndpointUpdate(<redacted>)")
    }
}

impl EndpointUpdate {
    /// Apply only the independent root gate, retaining the bound route's local preferences.
    pub fn apply_prompt_cache_switch(&mut self, global: bool) -> bool {
        let enabled = global && self.prompt_cache_overrides.prompt_cache.unwrap_or(true);
        let changed = enabled != self.prompt_cache.enabled;
        self.prompt_cache.enabled = enabled;
        changed
    }

    pub fn child_cache_pinned_seed(&self) -> Option<String> {
        let pinned = self.prompt_cache.pinned_key.as_deref()?;
        self.redactor().child_cache_seed(
            pinned,
            self.header_values.may_resolve_credentials(&self.headers),
        )
    }

    fn redactor(&self) -> crate::EndpointRedactor {
        crate::EndpointRedactor::from_endpoint_parts(
            self.api_key.as_deref(),
            &self.headers,
            &self.query_params,
            &self.base_url,
            self.api_backend,
            self.models_url.as_deref(),
        )
    }

    /// If a local cache preference contains credentials, resolve it again from
    /// the verified configuration source on recovery instead of writing it to disk.
    pub fn persistable_prompt_cache_overrides(&self) -> Option<protocol::PromptCacheOverrides> {
        let local = &self.prompt_cache_overrides;
        crate::EndpointRedactor::can_persist_cache_overrides(
            local,
            self.header_values,
            &self.headers,
            || self.redactor(),
        )
        .then(|| local.clone())
    }

    pub fn with_parallel_tool_calls(mut self, parallel: Option<bool>) -> Self {
        self.parallel_tool_calls = parallel;
        self.parallel_tool_calls_overridden = parallel.is_some();
        self
    }

    pub(crate) fn from_config(config: &SamplerConfig) -> Self {
        Self {
            base_url: config.base_url.clone(),
            api_key: config.api_key.clone(),
            api_backend: config.api_backend,
            auth_scheme: config.auth_scheme,
            headers: config.headers.clone(),
            header_values: config.header_values,
            command_cwd: config.command_cwd.clone(),
            query_params: config.query_params.clone(),
            model: config.model.clone(),
            context_window: config.context_window,
            max_completion_tokens: config.max_completion_tokens,
            context_window_overridden: config.context_window_overridden,
            max_completion_tokens_overridden: config.max_completion_tokens_overridden,
            parallel_tool_calls: config.parallel_tool_calls,
            parallel_tool_calls_overridden: config.parallel_tool_calls_overridden,
            model_discovery: config.model_discovery,
            models_url: config.models_url.clone(),
            models_inherit_request_config: config.models_inherit_request_config,
            prompt_cache: config.prompt_cache.clone(),
            prompt_cache_overrides: config.prompt_cache_overrides.clone(),
            include_stream_options: config.include_stream_options,
            accepts_images: config.accepts_images,
        }
    }
}

/// The execution configuration selected in sampler command order.
#[derive(Clone)]
pub struct NativeTurnBinding {
    owner: Arc<SamplerExternal>,
    pub(crate) config: Arc<SamplerConfig>,
    cache_limit: CacheLimit,
    #[cfg(feature = "test-util")]
    scripted_default: bool,
}

impl NativeTurnBinding {
    /// Project only the public identifiers of this immutable execution endpoint.
    pub fn cache_trace_fields(
        &self,
        session_id: &str,
        raw: Option<&str>,
        wire: Option<&str>,
    ) -> crate::CacheTraceFields {
        self.config.cache_trace_fields(session_id, raw, wire)
    }
    pub fn generation(&self) -> u64 {
        self.config.generation
    }
    pub fn replay_scope(&self) -> &ProviderScope {
        &self.config.provider_scope
    }
    pub fn child_cache_pinned_seed(&self) -> Option<String> {
        self.config.child_cache_pinned_seed()
    }
    /// Check the exact public route preferences against this request's credentials.
    pub fn can_persist_cache_overrides(&self, local: &protocol::PromptCacheOverrides) -> bool {
        crate::EndpointRedactor::can_persist_cache_overrides(
            local,
            self.config.header_values,
            &self.config.headers,
            || crate::EndpointRedactor::from_config(&self.config),
        )
    }
    pub fn prompt_cache_policy(&self) -> &protocol::PromptCachePolicy {
        &self.config.prompt_cache
    }

    /// Freeze the current root gate together with the selected native endpoint.
    pub fn with_prompt_cache_switch(mut self, global: bool) -> Self {
        let enabled = global
            && self
                .config
                .prompt_cache_overrides
                .prompt_cache
                .unwrap_or(true);
        if self.config.prompt_cache.enabled != enabled {
            Arc::make_mut(&mut self.config).prompt_cache.enabled = enabled;
        }
        self
    }

    /// Verify that the history was prepared for the selected execution endpoint.
    pub fn for_context(mut self, scope: &ProviderScope) -> Result<Self, SamplingAccessError> {
        #[cfg(feature = "test-util")]
        if self.scripted_default {
            // A script with no installed endpoint replays the caller's supplied fixture scope.
            let config = Arc::make_mut(&mut self.config);
            config.model = scope.model.clone();
            config.api_backend = scope.backend;
            config.provider_scope = scope.clone();
            return Ok(self);
        }
        if self.replay_scope() != scope {
            // Native children prepare history against the endpoint fingerprint, while
            // their initial sampler may tag provider state with a configured name.
            let origin = crate::derive_provider_scope(
                self.config.api_backend,
                None,
                &self.config.model,
                &self.config.base_url,
            )
            .map_err(|_| SamplingAccessError::ScopeMismatch)?;
            if &origin != scope {
                return Err(SamplingAccessError::ScopeMismatch);
            }
            // Encode history and tag the streamed response with the same verified identity.
            Arc::make_mut(&mut self.config).provider_scope = origin;
        }
        Ok(self)
    }
}

pub(crate) struct NativeBindingReply {
    owner: Arc<SamplerExternal>,
    reply: oneshot::Sender<NativeTurnBinding>,
}

impl NativeBindingReply {
    pub(crate) fn send(
        self,
        config: &SamplerConfig,
        cache_limit: CacheLimit,
        _scripted_default: bool,
    ) {
        let _ = self.reply.send(NativeTurnBinding {
            owner: self.owner,
            config: Arc::new(config.clone()),
            cache_limit,
            #[cfg(feature = "test-util")]
            scripted_default: _scripted_default,
        });
    }
}

pub(crate) enum SamplerCommand {
    BindNative(NativeBindingReply),
    SubmitBound {
        config: Arc<SamplerConfig>,
        cache_limit: CacheLimit,
        request_id: String,
        request: RequestPayload,
        token_estimate: RequestTokenEstimate,
    },
    Submit {
        request_id: String,
        request: RequestPayload,
        token_estimate: RequestTokenEstimate,
        permit: Option<Arc<PermitSnapshot>>,
    },
    Cancel {
        request_id: String,
    },
    RequestFinished {
        request_id: String,
    },
    GuardedReady {
        cache_limit: CacheLimit,
        request_id: String,
        request: RequestPayload,
        token_estimate: RequestTokenEstimate,
        config: SamplerConfig,
        discovered_windows: (Option<u64>, Option<u32>),
        permit: Arc<PermitSnapshot>,
        endpoint_generation: u64,
    },
    DiscoveryFinished {
        generation: u64,
        backend: ApiBackend,
        provider_id: String,
        model: String,
        discovered: SamplerConfig,
        discovered_windows: (Option<u64>, Option<u32>),
        permit: Option<SamplingPermit>,
    },
    PromptCacheSwitch {
        global: bool,
        endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
        ack: oneshot::Sender<Result<(), String>>,
    },
    UpdateEndpoint {
        update: EndpointUpdate,
        scope: Option<ProviderScope>,
        endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
        ack: oneshot::Sender<Result<(), String>>,
    },
    UpdateModel {
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
        endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
        ack: oneshot::Sender<Result<(), String>>,
    },
    /// Last external handle dropped. Exit even though this actor holds a sender.
    Stop,
}

impl SamplerCommand {
    /// Resolve a partial model update in actor order, not from a caller's
    /// potentially stale endpoint snapshot.
    pub(crate) fn resolve_model_update(self) -> Self {
        match self {
            Self::UpdateModel {
                model,
                context_window,
                max_completion_tokens,
                endpoint,
                ack,
            } => {
                let mut update = lock_endpoint(&endpoint).as_ref().clone();
                update.model = model;
                update.parallel_tool_calls = None;
                update.parallel_tool_calls_overridden = false;
                update.context_window = context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW);
                update.context_window_overridden = context_window.is_some();
                update.max_completion_tokens =
                    max_completion_tokens.unwrap_or(DEFAULT_MAX_COMPLETION_TOKENS);
                update.max_completion_tokens_overridden = max_completion_tokens.is_some();
                Self::UpdateEndpoint {
                    update,
                    scope: None,
                    endpoint,
                    ack,
                }
            }
            other => other,
        }
    }
}

/// Counts `SamplerHandle` clones. The actor also holds a command sender, so the
/// channel stays open after every external handle is gone unless the last drop
/// tells the actor to stop.
pub(crate) struct SamplerExternal {
    live: AtomicUsize,
}

impl SamplerExternal {
    pub(crate) fn one() -> Arc<Self> {
        Arc::new(Self {
            live: AtomicUsize::new(1),
        })
    }
}

#[cfg(feature = "test-util")]
type SubmitObserver = Arc<dyn Fn() + Send + Sync>;

/// Handle for a background sampler actor.
///
/// The handle is the primary entry point for submitting sampling requests,
/// canceling in-flight work, and subscribing to event notifications emitted by
/// the sampler.
pub struct SamplerHandle {
    pub(crate) access: Option<Arc<GuardedAccess>>,
    pub(crate) cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    pub(crate) event_tx: broadcast::Sender<SamplingEvent>,
    pub(crate) sink: SamplingSink,
    #[cfg(feature = "test-util")]
    pub(crate) subscriptions: Arc<AtomicU32>,
    pub(crate) runtime: Arc<Mutex<SamplerRuntimeConfig>>,
    pub(crate) endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
    /// Keeps the watch open for `model_windows` subscribers. The actor publishes
    /// through its own clone of this sender.
    pub(crate) windows_tx: watch::Sender<(u64, u32)>,
    pub(crate) external: Arc<SamplerExternal>,
    #[cfg(feature = "test-util")]
    pub(crate) submit_observer: Arc<Mutex<Option<SubmitObserver>>>,
}

impl Clone for SamplerHandle {
    fn clone(&self) -> Self {
        self.external.live.fetch_add(1, Ordering::SeqCst);
        Self {
            access: self.access.clone(),
            cmd_tx: self.cmd_tx.clone(),
            event_tx: self.event_tx.clone(),
            sink: self.sink.clone(),
            #[cfg(feature = "test-util")]
            subscriptions: Arc::clone(&self.subscriptions),
            runtime: Arc::clone(&self.runtime),
            endpoint: Arc::clone(&self.endpoint),
            windows_tx: self.windows_tx.clone(),
            external: Arc::clone(&self.external),
            #[cfg(feature = "test-util")]
            submit_observer: Arc::clone(&self.submit_observer),
        }
    }
}

impl Drop for SamplerHandle {
    fn drop(&mut self) {
        if self.external.live.fetch_sub(1, Ordering::SeqCst) == 1 {
            if let Some(access) = &self.access {
                access.stop.cancel();
            }
            let _ = self.cmd_tx.send(SamplerCommand::Stop);
        }
    }
}

pub(crate) fn publish_model_windows(
    windows_tx: &watch::Sender<(u64, u32)>,
    context_window: u64,
    max_completion_tokens: u32,
) {
    let pair = (context_window, max_completion_tokens);
    windows_tx.send_if_modified(|current| {
        if *current == pair {
            return false;
        }
        *current = pair;
        true
    });
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SamplerRuntimeConfig {
    pub context_window: u64,
    pub max_completion_tokens: u32,
    pub context_window_overridden: bool,
    pub max_completion_tokens_overridden: bool,
    pub discovered_context_window: Option<u64>,
    pub discovered_max_completion_tokens: Option<u32>,
    pub parallel_tool_calls: Option<bool>,
    pub auto_compact_threshold_percent: u8,
}

impl Default for SamplerRuntimeConfig {
    fn default() -> Self {
        Self {
            context_window: DEFAULT_CONTEXT_WINDOW,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            context_window_overridden: false,
            max_completion_tokens_overridden: false,
            discovered_context_window: None,
            discovered_max_completion_tokens: None,
            parallel_tool_calls: None,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
        }
    }
}

pub(crate) fn spawn_model_discovery(
    mut config: SamplerConfig,
    client: SamplingHttpClient,
    discovery_tx: mpsc::UnboundedSender<SamplerCommand>,
    access: Option<Arc<GuardedAccess>>,
) {
    let generation = config.generation;
    let backend = config.api_backend;
    let provider_id = config.provider_scope.provider_id.clone();
    let model = config.model.clone();
    tokio::spawn(async move {
        let permit = match access.as_ref() {
            Some(access) => match access.begin(&config.provider_scope) {
                Ok(permit) if !access.stop.is_cancelled() && access.source.is_current(&permit) => {
                    Some(permit)
                }
                _ => return,
            },
            None => None,
        };
        let discovered_windows =
            if let Some((access, permit)) = access.as_ref().zip(permit.as_ref()) {
                let endpoint_generation = config.generation;
                let (resolved, discovered) = access
                    .resolve_config(permit.snapshot.clone(), &client)
                    .await;
                config = resolved;
                config.generation = endpoint_generation;
                discovered
            } else {
                let capabilities = crate::models::apply_discovered_model_capabilities_with_client(
                    &mut config,
                    &client,
                )
                .await;
                (
                    (!config.context_window_overridden)
                        .then_some(capabilities.context_window)
                        .flatten(),
                    (!config.max_completion_tokens_overridden)
                        .then_some(capabilities.max_completion_tokens)
                        .flatten(),
                )
            };
        let _ = discovery_tx.send(SamplerCommand::DiscoveryFinished {
            generation,
            backend,
            provider_id,
            model,
            discovered: config,
            discovered_windows,
            permit,
        });
    });
}

pub(crate) fn lock_endpoint(
    endpoint: &Mutex<Arc<EndpointUpdate>>,
) -> MutexGuard<'_, Arc<EndpointUpdate>> {
    endpoint
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn recv_ack(ack_rx: oneshot::Receiver<Result<(), String>>) -> Result<(), EndpointUpdateFailure> {
    let waited = match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(|| ack_rx.blocking_recv()),
        Err(_) => ack_rx.blocking_recv(),
    };
    waited
        .map_err(|_| EndpointUpdateFailure::Unconfirmed)?
        .map_err(EndpointUpdateFailure::Rejected)
}

#[cfg(test)]
type EndpointAckHook = Arc<dyn Fn(&EndpointUpdate) + Send + Sync>;
#[cfg(test)]
static AFTER_ENDPOINT_ACK: Mutex<Option<EndpointAckHook>> = Mutex::new(None);
#[cfg(test)]
type ModelEnqueueHook = Arc<dyn Fn(&str) + Send + Sync>;
#[cfg(test)]
static BEFORE_MODEL_ENQUEUE: Mutex<Option<ModelEnqueueHook>> = Mutex::new(None);

#[cfg(test)]
pub(crate) static DROP_APPLIED_ENDPOINT_ACK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) const DROP_APPLIED_ENDPOINT_ACK_MODEL: &str = "sampler-test-applied-ack-lost";

pub(crate) fn lock_runtime(
    runtime: &Mutex<SamplerRuntimeConfig>,
) -> MutexGuard<'_, SamplerRuntimeConfig> {
    runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl SamplerHandle {
    fn runtime_config(&self) -> MutexGuard<'_, SamplerRuntimeConfig> {
        lock_runtime(&self.runtime)
    }

    /// Spawns a new sampler actor with the provided configuration and returns a
    /// handle to interact with it.
    pub fn spawn(config: SamplerConfig) -> Self {
        Self::spawn_inner(config, None)
    }

    /// Opt-in connection authorization. Legacy submit is denied on this handle.
    /// Each root/child/queued turn calls `begin_turn` when it actually starts.
    pub fn spawn_with_access(config: SamplerConfig, access: Arc<dyn SamplingAccess>) -> Self {
        let access = Arc::new(GuardedAccess::new(access, config.provider_scope.clone()));
        Self::spawn_inner(config, Some(access))
    }

    fn spawn_inner(config: SamplerConfig, access: Option<Arc<GuardedAccess>>) -> Self {
        assert!(
            config.validate_provider_scope().is_ok(),
            "provider_scope must match api_backend and model"
        );
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(1024);
        let sink = SamplingSink::new(event_tx.clone());
        #[cfg(feature = "test-util")]
        let subscriptions = Arc::new(AtomicU32::new(0));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: config.context_window,
            max_completion_tokens: config.max_completion_tokens,
            context_window_overridden: config.context_window_overridden,
            max_completion_tokens_overridden: config.max_completion_tokens_overridden,
            discovered_context_window: None,
            discovered_max_completion_tokens: None,
            parallel_tool_calls: config.parallel_tool_calls,
            auto_compact_threshold_percent: config.auto_compact_threshold_percent,
        }));
        let endpoint = Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&config))));
        let (windows_tx, _) = watch::channel((config.context_window, config.max_completion_tokens));
        let client = sampling_client();
        tokio::spawn(actor::run(
            cmd_rx,
            cmd_tx.clone(),
            sink.clone(),
            runtime.clone(),
            windows_tx.clone(),
            client.clone(),
            access
                .as_ref()
                .map(|access| (access.clone(), config.clone())),
        ));
        spawn_model_discovery(config, client, cmd_tx.clone(), access.clone());
        Self {
            access,
            cmd_tx,
            event_tx,
            sink,
            #[cfg(feature = "test-util")]
            subscriptions,
            runtime,
            endpoint,
            windows_tx,
            external: SamplerExternal::one(),
            #[cfg(feature = "test-util")]
            submit_observer: Arc::new(Mutex::new(None)),
        }
    }

    pub fn is_guarded(&self) -> bool {
        self.access.is_some()
    }

    /// Native sessions use their configured catalog. Guarded sessions must
    /// explicitly allow an automatic model change before advertising it.
    pub fn allows_child_model(&self, provider: &str, model: &str) -> bool {
        self.access
            .as_ref()
            .is_none_or(|guard| guard.source.allows_child_model(provider, model))
    }

    /// Native handles have no access. Guarded handles must return a permit.
    /// `Unavailable` is not turned into a Native submit.
    pub fn begin_execution(&self) -> Result<TurnSampling, SamplingAccessError> {
        if self.access.is_none() {
            return Ok(TurnSampling::Native);
        }
        self.begin_turn().map(TurnSampling::Guarded)
    }

    /// Acquire exactly once at actual turn start. Keep the non-Clone token until
    /// that turn ends; borrow it for retries and tool follow-up samples.
    /// This does not block on model discovery: guarded submissions resolve the
    /// same source generation's windows before starting their HTTP request.
    pub fn begin_turn(&self) -> Result<SamplingPermit, SamplingAccessError> {
        let access = self
            .access
            .as_ref()
            .ok_or(SamplingAccessError::Unavailable)?;
        let scope = access
            .scope
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        access.begin(&scope)
    }

    fn validate_request_owner(&self, request: &RequestPayload) -> Result<(), SamplingAccessError> {
        if self
            .sink
            .budget()
            .as_ref()
            .is_some_and(|budget| !request.belongs_to(budget))
        {
            return Err(SamplingAccessError::ContentBudgetExceeded);
        }
        Ok(())
    }

    pub fn submit_with_permit(
        &self,
        request_id: String,
        request: impl Into<RequestPayload>,
        permit: &SamplingPermit,
    ) -> Result<(), SamplingAccessError> {
        let request = request.into();
        self.validate_request_owner(&request)?;
        let access = self
            .access
            .as_ref()
            .ok_or(SamplingAccessError::OwnerMismatch)?;
        access.validate_submission(permit, &request.provider_scope)?;
        if request.model != permit.scope().model {
            return Err(SamplingAccessError::ScopeMismatch);
        }
        let token_estimate = estimate_request_token_budget(&request);
        self.cmd_tx
            .send(SamplerCommand::Submit {
                request_id,
                request,
                token_estimate,
                permit: Some(permit.snapshot.clone()),
            })
            .map_err(|_| SamplingAccessError::Unavailable)
    }

    pub async fn bind_native_turn(&self) -> Result<NativeTurnBinding, SamplingAccessError> {
        if self.access.is_some() {
            return Err(SamplingAccessError::AuthRequired);
        }
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SamplerCommand::BindNative(NativeBindingReply {
                owner: self.external.clone(),
                reply,
            }))
            .map_err(|_| SamplingAccessError::Unavailable)?;
        rx.await.map_err(|_| SamplingAccessError::Unavailable)
    }

    pub fn submit_bound_turn(
        &self,
        binding: NativeTurnBinding,
        request_id: String,
        request: RequestPayload,
        token_estimate: Option<RequestTokenEstimate>,
    ) -> Result<(), SamplingAccessError> {
        if !Arc::ptr_eq(&binding.owner, &self.external) {
            return Err(SamplingAccessError::ExecutorMismatch);
        }
        if binding.replay_scope() != &request.provider_scope
            || binding.replay_scope().model != request.model
        {
            return Err(SamplingAccessError::ScopeMismatch);
        }
        self.validate_request_owner(&request)?;
        let token_estimate =
            token_estimate.unwrap_or_else(|| estimate_request_token_budget(&request));
        #[cfg(feature = "test-util")]
        self.notify_submit_observer();
        self.cmd_tx
            .send(SamplerCommand::SubmitBound {
                config: binding.config,
                cache_limit: binding.cache_limit,
                request_id,
                request,
                token_estimate,
            })
            .map_err(|_| SamplingAccessError::Unavailable)
    }

    #[cfg(feature = "test-util")]
    fn notify_submit_observer(&self) {
        let observer = self.submit_observer.lock().unwrap().clone();
        if let Some(observer) = observer {
            observer();
        }
    }

    /// One submit path for a turn. Native ignores the permit. Guarded requires it.
    pub fn submit_for_turn(
        &self,
        request_id: String,
        request: impl Into<RequestPayload>,
        token_estimate: Option<RequestTokenEstimate>,
        permit: Option<&SamplingPermit>,
    ) -> Result<(), SamplingAccessError> {
        let request = request.into();
        self.validate_request_owner(&request)?;
        let token_estimate =
            token_estimate.unwrap_or_else(|| estimate_request_token_budget(&request));
        if self.access.is_none() {
            #[cfg(feature = "test-util")]
            self.notify_submit_observer();
            return self
                .cmd_tx
                .send(SamplerCommand::Submit {
                    request_id,
                    request,
                    token_estimate,
                    permit: None,
                })
                .map_err(|_| SamplingAccessError::Unavailable);
        }
        let Some(permit) = permit else {
            return Err(SamplingAccessError::AuthRequired);
        };
        self.submit_with_permit(request_id, request, permit)
    }

    /// Queues a new sampling request for the sampler.
    pub fn submit(&self, request_id: String, request: ConversationRequest) {
        let token_estimate = estimate_request_token_budget(&request);
        self.submit_with_token_estimate(request_id, request, token_estimate);
    }

    /// Queues a sampling request along with a precomputed token estimate,
    /// letting callers that already estimated the request avoid recomputing it.
    pub fn submit_with_token_estimate(
        &self,
        request_id: String,
        request: impl Into<RequestPayload>,
        token_estimate: RequestTokenEstimate,
    ) {
        let request = request.into();
        if self.validate_request_owner(&request).is_err() {
            let _ = self.sink.send(SamplingEvent::Error {
                request_id,
                error: crate::SamplingError::BudgetExceeded { bytes: 0 },
            });
            return;
        }
        if self.access.is_some() {
            let _ = self.sink.send(SamplingEvent::Error {
                request_id,
                error: crate::SamplingError::Config {
                    message: SamplingAccessError::AuthRequired.to_string(),
                },
            });
            return;
        }
        let _ = self.cmd_tx.send(SamplerCommand::Submit {
            request_id,
            request,
            token_estimate,
            permit: None,
        });
    }

    /// Requests cancellation for a previously submitted sampling job.
    pub fn cancel(&self, request_id: &str) {
        let _ = self.cmd_tx.send(SamplerCommand::Cancel {
            request_id: request_id.to_string(),
        });
    }

    /// Wait until the sampler has applied the root cache switch to its bound route.
    pub async fn apply_prompt_cache_switch(&self, global: bool) -> Result<(), String> {
        let (ack, response) = oneshot::channel();
        self.cmd_tx
            .send(SamplerCommand::PromptCacheSwitch {
                global,
                endpoint: self.endpoint.clone(),
                ack,
            })
            .map_err(|_| "sampler channel closed".to_string())?;
        response
            .await
            .map_err(|_| "sampler channel closed".to_string())?
    }

    /// Replaces the live endpoint and waits until the actor has applied it.
    /// A rejected update leaves the endpoint unchanged. If the actor closes
    /// after the command is sent but before acknowledging it, the outcome is
    /// unknown; inspect the endpoint or reconcile with the actor before retrying.
    /// A current-thread runtime fails before the command is sent.
    pub fn update_endpoint(&self, update: EndpointUpdate) -> Result<(), String> {
        self.update_endpoint_inner(update, None)
            .map_err(|error| error.to_string())
    }

    /// Switch a named route. Guarded authorization uses the route name;
    /// unguarded replay state remains scoped to the actual endpoint.
    pub fn update_endpoint_for_route(
        &self,
        update: EndpointUpdate,
        provider: &str,
    ) -> Result<(), String> {
        self.try_update_route_endpoint(update, provider)
            .map_err(|error| error.to_string())
    }

    /// Distinguish a known pre-apply rejection from a submitted but
    /// unacknowledged endpoint replacement.
    pub fn try_update_route_endpoint(
        &self,
        update: EndpointUpdate,
        provider: &str,
    ) -> Result<(), EndpointUpdateFailure> {
        if self.access.is_some() && !provider.is_empty() {
            let scope = crate::derive_provider_scope(
                update.api_backend,
                Some(provider),
                update.model.clone(),
                &update.base_url,
            )
            .map_err(|err| EndpointUpdateFailure::Rejected(err.to_string()))?;
            self.update_endpoint_inner(update, Some(scope))
        } else {
            self.update_endpoint_inner(update, None)
        }
    }

    /// Preserve the configured provider identity rather than deriving it from a URL.
    pub fn update_endpoint_scoped(
        &self,
        update: EndpointUpdate,
        scope: ProviderScope,
    ) -> Result<(), String> {
        if scope.backend != update.api_backend
            || scope.model != update.model
            || scope.provider_id.trim().is_empty()
        {
            return Err(SamplingAccessError::ScopeMismatch.to_string());
        }
        self.update_endpoint_inner(update, Some(scope))
            .map_err(|error| error.to_string())
    }

    fn update_endpoint_inner(
        &self,
        update: EndpointUpdate,
        scope: Option<ProviderScope>,
    ) -> Result<(), EndpointUpdateFailure> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
                return Err(EndpointUpdateFailure::Rejected(
                    "endpoint update requires the multi-thread runtime".into(),
                ));
            }
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope,
                endpoint: Arc::clone(&self.endpoint),
                ack: ack_tx,
            })
            .map_err(|_| EndpointUpdateFailure::Rejected("sampler channel closed".into()))?;
        recv_ack(ack_rx)?;
        #[cfg(test)]
        {
            let hook = AFTER_ENDPOINT_ACK.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(&update);
            }
        }
        Ok(())
    }

    /// Updates the model on the current endpoint. Omitted windows become the
    /// built-in defaults and are discoverable again; they do not keep the
    /// previous model's values.
    pub fn update_model(
        &self,
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
    ) -> Result<(), String> {
        #[cfg(test)]
        {
            let hook = BEFORE_MODEL_ENQUEUE.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(&model);
            }
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
                return Err("endpoint update requires the multi-thread runtime".to_string());
            }
        }
        let (ack, response) = oneshot::channel();
        self.cmd_tx
            .send(SamplerCommand::UpdateModel {
                model,
                context_window,
                max_completion_tokens,
                endpoint: Arc::clone(&self.endpoint),
                ack,
            })
            .map_err(|_| "sampler channel closed".to_string())?;
        recv_ack(response).map_err(|error| error.to_string())
    }

    /// Subscribes to sampler events and returns a broadcast receiver.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SamplingEvent> {
        #[cfg(feature = "test-util")]
        self.subscriptions.fetch_add(1, Ordering::SeqCst);
        self.event_tx.subscribe()
    }

    /// Shared connection content budget. `None` keeps the native sink.
    pub fn set_content_budget(&self, budget: Option<Arc<protocol::ContentBudget>>) {
        self.sink.set_budget(budget);
    }

    /// Move the reservation for one consumed sampling event to the caller.
    /// Dropping it here would free the bytes while they are still pending.
    pub fn take_delivered(&self) -> Option<protocol::ContentReservation> {
        self.sink.take_one()
    }

    /// `Lagged(n)` skipped `n` events. Release that many inflight reservations.
    pub fn release_lagged(&self, skipped: u64) {
        self.sink.release_n(skipped);
    }

    pub fn context_window(&self) -> u64 {
        self.runtime_config().context_window
    }

    pub fn discovered_windows(&self) -> (Option<u64>, Option<u32>) {
        let runtime = self.runtime_config();
        (
            runtime.discovered_context_window,
            runtime.discovered_max_completion_tokens,
        )
    }

    /// Runtime context window and max output. Discovery publishes here without
    /// rewriting the endpoint last confirmed by `update_endpoint`.
    ///
    /// The receiver starts at the current value (`borrow` sees it; `changed`
    /// waits for the next publish).
    pub fn model_windows(&self) -> watch::Receiver<(u64, u32)> {
        self.windows_tx.subscribe()
    }

    /// Observe a Native turn submit synchronously, immediately before enqueue.
    #[cfg(feature = "test-util")]
    pub fn test_observe_turn_submit(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        *self.submit_observer.lock().unwrap() = Some(observer);
    }

    /// Test stand-in for a discovery merge: runtime windows only.
    #[cfg(feature = "test-util")]
    pub fn test_set_runtime_windows(&self, context_window: u64, max_completion_tokens: u32) {
        {
            let mut runtime = lock_runtime(&self.runtime);
            runtime.context_window = context_window;
            runtime.max_completion_tokens = max_completion_tokens;
            if !runtime.context_window_overridden {
                runtime.discovered_context_window = (context_window > 0).then_some(context_window);
            }
            if !runtime.max_completion_tokens_overridden {
                runtime.discovered_max_completion_tokens =
                    (max_completion_tokens > 0).then_some(max_completion_tokens);
            }
        }
        publish_model_windows(&self.windows_tx, context_window, max_completion_tokens);
    }

    /// Borrow an endpoint snapshot without cloning its private strings.
    /// The endpoint may change concurrently after this snapshot is taken.
    /// The callback is synchronous and must not re-enter endpoint mutation.
    pub fn with_current_endpoint<R>(&self, inspect: impl FnOnce(&EndpointUpdate) -> R) -> R {
        let snapshot = Arc::clone(&lock_endpoint(&self.endpoint));
        inspect(&snapshot)
    }

    /// Endpoint most recently applied by the actor, including an update whose
    /// acknowledgment could not be delivered to its caller.
    pub fn current_endpoint(&self) -> EndpointUpdate {
        lock_endpoint(&self.endpoint).as_ref().clone()
    }

    pub fn accepts_images(&self) -> bool {
        lock_endpoint(&self.endpoint).accepts_images
    }

    pub fn parallel_tool_calls(&self) -> Option<bool> {
        self.runtime_config().parallel_tool_calls
    }

    pub fn set_parallel_tool_calls(&self, value: Option<bool>) {
        lock_runtime(&self.runtime).parallel_tool_calls = value;
    }

    /// Model id on the endpoint last confirmed by `update_endpoint`.
    pub fn model(&self) -> String {
        lock_endpoint(&self.endpoint).model.clone()
    }

    pub fn max_completion_tokens(&self) -> u32 {
        self.runtime_config().max_completion_tokens
    }

    pub fn auto_compact_threshold_percent(&self) -> u8 {
        self.runtime_config().auto_compact_threshold_percent
    }

    pub fn set_auto_compact_threshold_percent(&self, percent: u8) {
        lock_runtime(&self.runtime).auto_compact_threshold_percent = percent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ApiBackend, AuthScheme, ProviderScope};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_model_preserves_endpoint_applied_after_its_stale_read() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                *BEFORE_MODEL_ENQUEUE.lock().unwrap() = None;
            }
        }
        let _reset = Reset;
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(1);
        let resume_rx = Mutex::new(resume_rx);
        *BEFORE_MODEL_ENQUEUE.lock().unwrap() = Some(Arc::new(move |model| {
            if model != "stale-read-new-model" {
                return;
            }
            let _ = entered_tx.send(());
            let _ = resume_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5));
        }));
        let handle = SamplerHandle::spawn(sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        )));
        let model_handle = handle.clone();
        let model = tokio::task::spawn_blocking(move || {
            model_handle.update_model("stale-read-new-model".into(), Some(333_333), Some(77))
        });
        let entered = tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .is_ok()
        })
        .await
        .unwrap();
        let mut endpoint = handle.current_endpoint();
        endpoint.base_url = "https://second.invalid/v1".into();
        let other = handle.clone();
        let updated = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::task::spawn_blocking(move || other.update_endpoint(endpoint)),
        )
        .await;
        let _ = resume_tx.send(());
        let completed = tokio::time::timeout(std::time::Duration::from_secs(3), model).await;
        assert!(entered, "model update did not reach snapshot gate");
        assert!(matches!(updated, Ok(Ok(Ok(())))), "endpoint update failed");
        assert!(matches!(completed, Ok(Ok(Ok(())))), "model update failed");
        let final_endpoint = handle.current_endpoint();
        assert!(
            final_endpoint.base_url == "https://second.invalid/v1",
            "model update overwrote a newer endpoint"
        );
        assert!(
            final_endpoint.model == "stale-read-new-model",
            "model update did not apply"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scripted_model_update_preserves_endpoint_and_resets_windows() {
        let (handle, probe) = crate::scripted::scripted_handle(vec![]);
        let mut endpoint = handle.current_endpoint();
        endpoint.base_url = "https://scripted.invalid/v1".into();
        let target = handle.clone();
        assert!(
            tokio::task::spawn_blocking(move || target.update_endpoint(endpoint))
                .await
                .unwrap()
                .is_ok()
        );
        let target = handle.clone();
        assert!(tokio::task::spawn_blocking(move || target.update_model(
            "model-after".into(),
            None,
            None
        ))
        .await
        .unwrap()
        .is_ok());
        let result = handle.current_endpoint();
        assert!(result.base_url == "https://scripted.invalid/v1" && result.model == "model-after");
        assert_eq!(result.context_window, DEFAULT_CONTEXT_WINDOW);
        assert_eq!(result.max_completion_tokens, DEFAULT_MAX_COMPLETION_TOKENS);
        assert!(!result.context_window_overridden && !result.max_completion_tokens_overridden);
        probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
        let target = handle.clone();
        assert!(tokio::task::spawn_blocking(move || target.update_model(
            "rejected".into(),
            Some(7),
            Some(3)
        ))
        .await
        .unwrap()
        .is_err());
        assert!(
            handle.current_endpoint().model == "model-after",
            "rejected model update changed endpoint"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn endpoint_inspector_does_not_block_actor_commands() {
        let handle = SamplerHandle::spawn(sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        )));
        let mut windows = handle.model_windows();
        let mut update = handle.current_endpoint();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (barrier_tx, barrier_rx) = std::sync::mpsc::sync_channel(1);
        let inspect_handle = handle.clone();
        let inspection = tokio::task::spawn_blocking(move || {
            inspect_handle.with_current_endpoint(|_| {
                let _ = entered_tx.send(());
                matches!(
                    barrier_rx.recv_timeout(std::time::Duration::from_secs(2)),
                    Ok(true)
                )
            })
        });
        assert!(
            matches!(
                tokio::time::timeout(std::time::Duration::from_secs(3), entered_rx).await,
                Ok(Ok(()))
            ),
            "inspector did not start"
        );
        update.context_window = 777_777;
        let (first_ack, first_rx) = oneshot::channel();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack: first_ack,
            })
            .unwrap_or_else(|_| panic!("actor unavailable"));
        let mut invalid = update;
        invalid.base_url = "invalid URL".into();
        let (second_ack, second_rx) = oneshot::channel();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: invalid,
                scope: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack: second_ack,
            })
            .unwrap_or_else(|_| panic!("actor unavailable"));
        let forward = tokio::spawn(async move {
            let result = second_rx.await;
            let _ = barrier_tx.send(matches!(result, Ok(Err(_))));
        });
        let signalled =
            tokio::time::timeout(std::time::Duration::from_secs(3), windows.changed()).await;
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), inspection).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), first_rx).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), forward).await;
        assert!(
            matches!(signalled, Ok(Ok(()))),
            "actor did not reach the first update"
        );
        assert!(
            matches!(outcome, Ok(Ok(true))),
            "inspector blocked later actor commands"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_endpoint_ack_order_cannot_revert_confirmed_endpoint() {
        struct ResetHook;
        impl Drop for ResetHook {
            fn drop(&mut self) {
                *AFTER_ENDPOINT_ACK.lock().unwrap() = None;
            }
        }
        let _reset = ResetHook;
        let (arrived_tx, arrived_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let release_rx = Mutex::new(release_rx);
        *AFTER_ENDPOINT_ACK.lock().unwrap() = Some(Arc::new(move |update| {
            if update.model == "sampler-order-first" {
                let _ = arrived_tx.send(());
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5));
            }
        }));
        let config = sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        ));
        let handle = SamplerHandle::spawn(config);
        let mut first = handle.current_endpoint();
        first.model = "sampler-order-first".into();
        first.context_window = 111_111;
        let mut second = first.clone();
        second.model = "sampler-order-second".into();
        second.context_window = 222_222;
        let first_handle = handle.clone();
        let first_task = tokio::task::spawn_blocking(move || first_handle.update_endpoint(first));
        let arrived = tokio::task::spawn_blocking(move || {
            arrived_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .is_ok()
        })
        .await
        .unwrap();
        let second_handle = handle.clone();
        let second_task =
            tokio::task::spawn_blocking(move || second_handle.update_endpoint(second));
        let second_result =
            tokio::time::timeout(std::time::Duration::from_secs(3), second_task).await;
        let _ = release_tx.send(());
        let first_result =
            tokio::time::timeout(std::time::Duration::from_secs(3), first_task).await;
        assert!(arrived, "first endpoint update did not reach the ack gate");
        assert!(
            matches!(second_result, Ok(Ok(Ok(())))),
            "second endpoint update did not complete"
        );
        assert!(
            matches!(first_result, Ok(Ok(Ok(())))),
            "first endpoint update did not complete"
        );
        assert_eq!(
            handle.context_window(),
            222_222,
            "actor runtime did not retain second update"
        );
        assert!(
            handle.current_endpoint().model == "sampler-order-second",
            "confirmed endpoint reverted after the second actor update"
        );
    }

    #[tokio::test]
    async fn endpoint_update_with_dropped_ack_still_applies_in_actor_order() {
        let config = sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        ));
        let handle = SamplerHandle::spawn(config);
        let mut update = handle.current_endpoint();
        update.model = "ack-receiver-dropped".into();
        update.context_window = 123_456;
        let (ack, receiver) = oneshot::channel();
        drop(receiver);
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack,
            })
            .unwrap_or_else(|_| panic!("actor unavailable"));

        // The rejected command is a FIFO barrier; it must not change either
        // the successfully applied endpoint or the runtime window.
        let mut invalid = update.clone();
        invalid.base_url = "invalid URL".into();
        let (ack, receiver) = oneshot::channel();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: invalid,
                scope: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack,
            })
            .unwrap_or_else(|_| panic!("actor unavailable"));
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), receiver).await;
        assert!(
            matches!(result, Ok(Ok(Err(_)))),
            "invalid update must be rejected"
        );
        assert!(
            handle.current_endpoint() == update,
            "applied endpoint changed after rejected update"
        );
        assert_eq!(
            handle.context_window(),
            123_456,
            "runtime did not retain applied update"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn public_endpoint_update_reports_error_when_applied_ack_is_lost() {
        struct ResetFault;
        impl Drop for ResetFault {
            fn drop(&mut self) {
                DROP_APPLIED_ENDPOINT_ACK.store(false, Ordering::SeqCst);
            }
        }
        let _reset = ResetFault;
        let handle = SamplerHandle::spawn(sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        )));
        let mut update = handle.current_endpoint();
        update.model = DROP_APPLIED_ENDPOINT_ACK_MODEL.into();
        update.context_window = 456_789;
        DROP_APPLIED_ENDPOINT_ACK.store(true, Ordering::SeqCst);
        let caller = handle.clone();
        let expected = update.clone();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::task::spawn_blocking(move || caller.update_endpoint(update)),
        )
        .await;
        assert!(
            matches!(result, Ok(Ok(Err(_)))),
            "lost ack did not produce an error"
        );
        assert!(
            handle.current_endpoint() == expected,
            "applied endpoint was not retained"
        );
        assert_eq!(
            handle.context_window(),
            456_789,
            "actor runtime did not apply update"
        );
        DROP_APPLIED_ENDPOINT_ACK.store(true, Ordering::SeqCst);
        let caller = handle.clone();
        let same = expected.clone();
        let repeated = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                caller.try_update_route_endpoint(same, "another-route")
            }),
        )
        .await;
        assert!(
            matches!(repeated, Ok(Ok(Err(EndpointUpdateFailure::Unconfirmed)))),
            "same endpoint lost ack classification"
        );
        assert!(
            handle.current_endpoint() == expected,
            "same endpoint fixture changed descriptor"
        );

        // A subsequent valid public update demonstrates that losing an ack
        // does not stop the actor or leave the handle unable to reconcile.
        let mut next = expected;
        next.model = "sampler-test-ack-reconciled".into();
        next.context_window = 567_890;
        let caller = handle.clone();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::task::spawn_blocking(move || caller.update_endpoint(next)),
        )
        .await;
        assert!(
            matches!(result, Ok(Ok(Ok(())))),
            "reconciliation update failed"
        );
        assert_eq!(
            handle.context_window(),
            567_890,
            "actor did not process followup"
        );
        assert!(
            handle.current_endpoint().model == "sampler-test-ack-reconciled",
            "endpoint did not reconcile"
        );
        let actor_channel = handle.cmd_tx.clone();
        drop(handle);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), actor_channel.closed())
                .await
                .is_ok(),
            "sampler actor did not close its command channel"
        );
    }

    #[cfg(feature = "test-util")]
    #[tokio::test]
    async fn scripted_endpoint_rejection_and_dropped_ack_follow_actor_order() {
        let (handle, probe) = crate::scripted::scripted_handle(Vec::new());
        let mut update = handle.current_endpoint();
        update.model = "scripted-ack-receiver-dropped".into();
        update.context_window = 234_567;
        let (ack, receiver) = oneshot::channel();
        drop(receiver);
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack,
            })
            .unwrap_or_else(|_| panic!("scripted actor unavailable"));
        let (barrier_ack, barrier) = oneshot::channel();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack: barrier_ack,
            })
            .unwrap_or_else(|_| panic!("scripted actor unavailable"));
        assert!(
            matches!(
                tokio::time::timeout(std::time::Duration::from_secs(3), barrier).await,
                Ok(Ok(Ok(())))
            ),
            "scripted update barrier failed"
        );
        assert!(
            handle.current_endpoint() == update,
            "scripted endpoint not applied"
        );

        probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
        let mut rejected = update.clone();
        rejected.context_window = 345_678;
        let (ack, receiver) = oneshot::channel();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: rejected,
                scope: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack,
            })
            .unwrap_or_else(|_| panic!("scripted actor unavailable"));
        assert!(
            matches!(
                tokio::time::timeout(std::time::Duration::from_secs(3), receiver).await,
                Ok(Ok(Err(_)))
            ),
            "scripted rejection not reported"
        );
        assert!(
            handle.current_endpoint() == update,
            "rejected scripted update changed endpoint"
        );
        assert_eq!(
            handle.context_window(),
            234_567,
            "rejected scripted update changed runtime"
        );
    }

    fn sampler_config(provider_scope: ProviderScope) -> SamplerConfig {
        SamplerConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: None,
            model: "expected-model".into(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope,
        }
    }

    #[tokio::test]
    #[should_panic(expected = "provider_scope must match api_backend and model")]
    async fn spawn_rejects_drifted_provider_scope_in_all_builds() {
        let config = sampler_config(ProviderScope::new(
            ApiBackend::Messages,
            "provider",
            "wrong-model",
        ));
        let _ = SamplerHandle::spawn(config);
    }

    #[test]
    fn runtime_config_recovers_after_mutex_poisoning() {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(1);
        let sink = SamplingSink::new(event_tx.clone());
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows_tx, _) =
            watch::channel((DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS));
        let handle = SamplerHandle {
            access: None,
            cmd_tx,
            event_tx,
            sink,
            #[cfg(feature = "test-util")]
            subscriptions: Arc::new(AtomicU32::new(0)),
            runtime: runtime.clone(),
            endpoint: Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(
                &sampler_config(ProviderScope::new(
                    ApiBackend::Responses,
                    "provider",
                    "expected-model",
                )),
            )))),
            windows_tx,
            external: SamplerExternal::one(),
            #[cfg(feature = "test-util")]
            submit_observer: Arc::new(Mutex::new(None)),
        };
        let poisoned = std::panic::catch_unwind(move || {
            let _guard = runtime.lock().unwrap();
            panic!("poison runtime config");
        });
        assert!(poisoned.is_err());

        assert_eq!(handle.context_window(), DEFAULT_CONTEXT_WINDOW);
        assert_eq!(
            handle.max_completion_tokens(),
            DEFAULT_MAX_COMPLETION_TOKENS
        );
        assert_eq!(
            handle.auto_compact_threshold_percent(),
            DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT
        );
    }

    #[tokio::test]
    async fn set_auto_compact_threshold_updates_runtime() {
        let config = sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        ));
        let handle = SamplerHandle::spawn(config);
        assert_eq!(handle.auto_compact_threshold_percent(), 85);
        handle.set_auto_compact_threshold_percent(90);
        assert_eq!(handle.auto_compact_threshold_percent(), 90);
    }

    #[tokio::test]
    async fn dropping_the_last_handle_stops_the_actor() {
        let config = sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        ));
        let handle = SamplerHandle::spawn(config);
        let probe = handle.cmd_tx.clone();
        drop(handle);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if probe
                .send(SamplerCommand::Cancel {
                    request_id: "gone".into(),
                })
                .is_err()
            {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("sampler actor stayed alive after the last handle was dropped");
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_model_resets_parallel_tool_calls() {
        let config = sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        ))
        .with_parallel_tool_calls(Some(true));
        let handle = SamplerHandle::spawn(config);
        assert_eq!(handle.current_endpoint().parallel_tool_calls, Some(true));
        assert!(handle.current_endpoint().parallel_tool_calls_overridden);
        assert_eq!(handle.parallel_tool_calls(), Some(true));

        handle
            .update_model("new-model".into(), None, None)
            .expect("update_model");
        assert_eq!(handle.current_endpoint().parallel_tool_calls, None);
        assert!(!handle.current_endpoint().parallel_tool_calls_overridden);
        assert_eq!(handle.parallel_tool_calls(), None);
    }
}
