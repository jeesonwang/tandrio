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
    #[error("sampler route preview is stale")]
    StalePreview,
    #[error("sampler channel closed")]
    Unconfirmed,
}

#[derive(Clone, Copy)]
pub struct RoutePreview {
    pub windows: crate::ModelWindows,
    pub(crate) window_kind: Option<crate::WindowKind>,
    pub(crate) source: Option<crate::windows::SourceId>,
    pub(crate) auth_generation: Option<u64>,
    pub(crate) endpoint_generation: u64,
    pub(crate) valid_until: Option<tokio::time::Instant>,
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

/// Frozen window and scope parameters captured immediately before preflight.
#[derive(Clone)]
pub struct AttemptWindow {
    pub generation: u64,
    pub scope: ProviderScope,
    pub value: Option<crate::WindowValue>,
    pub max_output: u32,
    pub(crate) auth: Option<u64>,
    pub(crate) source: crate::windows::SourceId,
}

impl AttemptWindow {
    pub fn known(&self) -> Option<u64> {
        self.value.map(|v| v.tokens)
    }
}

/// The execution configuration selected in sampler command order.
#[derive(Clone)]
pub struct NativeTurnBinding {
    owner: Arc<SamplerExternal>,
    pub(crate) config: Arc<SamplerConfig>,
    cache_limit: CacheLimit,
    attempt: AttemptWindow,
    #[cfg(feature = "test-util")]
    scripted_default: bool,
}

impl NativeTurnBinding {
    pub fn attempt(&self) -> &AttemptWindow {
        &self.attempt
    }
    /// Project a display name against this attempt's immutable credentials.
    pub fn diagnostic_provider<'a>(&self, id: &'a str) -> &'a str {
        self.config.diagnostic_provider(id)
    }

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
            self.attempt.scope = scope.clone();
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
            Arc::make_mut(&mut self.config).provider_scope = origin.clone();
            self.attempt.scope = origin;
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
        attempt: AttemptWindow,
        _scripted_default: bool,
    ) {
        let _ = self.reply.send(NativeTurnBinding {
            owner: self.owner,
            config: Arc::new(config.clone()),
            cache_limit,
            attempt,
            #[cfg(feature = "test-util")]
            scripted_default: _scripted_default,
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProbeKey {
    pub(crate) source: crate::windows::SourceId,
    pub(crate) generation: u64,
    pub(crate) model: String,
    pub(crate) auth: Option<u64>,
}

pub(crate) struct PendingDiscovery {
    pub(crate) key: ProbeKey,
    pub(crate) bound: Option<Arc<PermitSnapshot>>,
}

#[derive(Default)]
pub(crate) struct RegularQueue {
    pub(crate) running: Option<ProbeKey>,
    pub(crate) pending: Option<PendingDiscovery>,
}

impl RegularQueue {
    pub(crate) fn enqueue(
        &mut self,
        next: ProbeKey,
        bound: Option<&Arc<PermitSnapshot>>,
    ) -> Option<ProbeKey> {
        if self.running.as_ref() == Some(&next) {
            return None;
        }
        if self.running.is_some() {
            // Do not replace an already bound refresh with an unbound request
            // for the same key while an older generation is still running.
            if bound.is_some() || self.pending.as_ref().is_none_or(|p| p.key != next) {
                self.pending = Some(PendingDiscovery {
                    key: next,
                    bound: bound.cloned(),
                });
            }
            return None;
        }
        self.running = Some(next.clone());
        Some(next)
    }

    pub(crate) fn finish(&mut self, finished: &ProbeKey) -> Option<PendingDiscovery> {
        if self.running.as_ref() != Some(finished) {
            return None;
        }
        self.running = None;
        self.pending.take()
    }
}

pub(crate) fn build_model_update(
    endpoint: &Arc<Mutex<Arc<EndpointUpdate>>>,
    model: String,
    context_window: Option<u64>,
    max_completion_tokens: Option<u32>,
) -> EndpointUpdate {
    let mut update = lock_endpoint(endpoint).as_ref().clone();
    update.model = model;
    update.parallel_tool_calls = None;
    update.parallel_tool_calls_overridden = false;
    update.context_window = context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW);
    update.context_window_overridden = context_window.is_some();
    update.max_completion_tokens = max_completion_tokens.unwrap_or(DEFAULT_MAX_COMPLETION_TOKENS);
    update.max_completion_tokens_overridden = max_completion_tokens.is_some();
    update
}

type UpdateAck = std::sync::mpsc::SyncSender<Result<(), String>>;

pub(crate) enum SamplerCommand {
    BindNative(NativeBindingReply),
    BindGuarded {
        permit: Arc<PermitSnapshot>,
        reply: oneshot::Sender<AttemptWindow>,
    },
    SubmitBound {
        config: Arc<SamplerConfig>,
        cache_limit: CacheLimit,
        attempt: AttemptWindow,
        request_id: String,
        request: RequestPayload,
        token_estimate: RequestTokenEstimate,
    },
    Submit {
        request_id: String,
        request: RequestPayload,
        token_estimate: RequestTokenEstimate,
        permit: Option<Arc<PermitSnapshot>>,
        attempt: Option<AttemptWindow>,
    },
    Cancel {
        request_id: String,
    },
    RequestFinished {
        request_id: String,
    },
    #[cfg_attr(not(test), allow(dead_code))]
    // Retained for direct guarded-ready actor contract tests.
    GuardedReady {
        cache_limit: CacheLimit,
        attempt: AttemptWindow,
        request_id: String,
        request: RequestPayload,
        token_estimate: RequestTokenEstimate,
        config: SamplerConfig,
        batch: Option<(Arc<crate::models::DiscoveryBatch>, tokio::time::Instant)>,
        discovered_windows: (Option<u64>, Option<u32>),
        permit: Arc<PermitSnapshot>,
        endpoint_generation: u64,
    },
    DiscoveryFinished {
        key: ProbeKey,
        backend: ApiBackend,
        provider_id: String,
        discovered: SamplerConfig,
        batch: Option<(Arc<crate::models::DiscoveryBatch>, tokio::time::Instant)>,
        discovered_windows: (Option<u64>, Option<u32>),
        permit: Option<SamplingPermit>,
    },
    RecheckFinished {
        key: ProbeKey,
        backend: ApiBackend,
        provider_id: String,
        discovered: SamplerConfig,
        batch: Option<(Arc<crate::models::DiscoveryBatch>, tokio::time::Instant)>,
        discovered_context: Option<u64>,
        permit: Option<SamplingPermit>,
    },
    EnablePrimaryRecheck,
    PrimarySuccess {
        attempt: AttemptWindow,
    },
    TtlExpired {
        source: crate::windows::SourceId,
        generation: u64,
        model: String,
        deadline: tokio::time::Instant,
    },
    PromptCacheSwitch {
        global: bool,
        endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
        ack: oneshot::Sender<Result<(), String>>,
    },
    UpdateEndpoint {
        update: EndpointUpdate,
        scope: Option<ProviderScope>,
        route_name: Option<String>,
        endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
        ack: UpdateAck,
    },
    UpdatePreparedEndpoint {
        update: EndpointUpdate,
        scope: Option<ProviderScope>,
        route_name: Option<String>,
        endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
        preview: RoutePreview,
        ack: UpdateAck,
    },
    UpdateModel {
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
        endpoint: Arc<Mutex<Arc<EndpointUpdate>>>,
        ack: UpdateAck,
    },
    /// Last external handle dropped. Exit even though this actor holds a sender.
    Stop,
}

impl SamplerCommand {
    /// Resolve a partial model update in actor order, not from a caller's
    /// potentially stale endpoint snapshot.
    #[cfg(feature = "test-util")]
    pub(crate) fn resolve_model_update(self) -> Self {
        match self {
            Self::UpdateModel {
                model,
                context_window,
                max_completion_tokens,
                endpoint,
                ack,
            } => {
                let update =
                    build_model_update(&endpoint, model, context_window, max_completion_tokens);
                Self::UpdateEndpoint {
                    update,
                    scope: None,
                    route_name: None,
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
    pub(crate) windows_tx: watch::Sender<crate::ModelWindows>,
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
    windows_tx: &watch::Sender<crate::ModelWindows>,
    windows: crate::ModelWindows,
) {
    windows_tx.send_if_modified(|current| {
        if *current == windows {
            return false;
        }
        *current = windows;
        true
    });
}

#[derive(Debug, Clone)]
pub(crate) struct SamplerRuntimeConfig {
    pub context_window: u64,
    pub max_completion_tokens: u32,
    pub context_window_overridden: bool,
    pub max_completion_tokens_overridden: bool,
    pub discovered_context_window: Option<u64>,
    pub discovered_max_completion_tokens: Option<u32>,
    pub parallel_tool_calls: Option<bool>,
    pub auto_compact_threshold_percent: u8,
    pub book: crate::windows::WindowBook,
    pub sources: crate::windows::Sources,
    pub active_window: Option<crate::WindowValue>,
    pub active_source: Option<crate::windows::SourceId>,
    pub active_generation: u64,
    pub active_model: String,
    pub active_catalog_expires_at: Option<tokio::time::Instant>,
    pub active_runtime_expires_at: Option<tokio::time::Instant>,
    pub imported_seeds: std::collections::HashSet<(crate::windows::SourceId, u64)>,
    pub active_seed_source: Option<crate::windows::SourceId>,
    pub active_auth_gen: Option<u64>,
}

impl SamplerRuntimeConfig {
    pub(crate) fn set_active_auth(
        &mut self,
        source: crate::windows::SourceId,
        auth: Option<u64>,
        seed: Option<&crate::DirectorySeed>,
    ) {
        if let Some(seed) = seed {
            self.import_directory_seed(source, seed);
        }
        self.active_seed_source = seed.map(|_| source);
        self.active_auth_gen = auth;
    }

    pub(crate) fn import_directory_seed(
        &mut self,
        source: crate::windows::SourceId,
        seed: &crate::DirectorySeed,
    ) -> bool {
        if !self.imported_seeds.insert((source, seed.auth_generation)) {
            return false;
        }
        self.book.merge_seed(source, &seed.cards, seed.observed_at);
        true
    }

    pub(crate) fn active_window_value(
        &self,
        now: tokio::time::Instant,
    ) -> Option<crate::WindowValue> {
        if self.context_window_overridden {
            (self.context_window > 0).then_some(crate::WindowValue {
                tokens: self.context_window,
                kind: crate::WindowKind::Explicit,
            })
        } else if let Some(source) = self.active_source {
            self.book.get(source, &self.active_model, None, now)
        } else {
            self.active_window.filter(|value| match value.kind {
                crate::WindowKind::Explicit => true,
                crate::WindowKind::Runtime => {
                    self.active_runtime_expires_at.is_none_or(|exp| now < exp)
                }
                crate::WindowKind::Catalog => {
                    self.active_catalog_expires_at.is_none_or(|exp| now < exp)
                }
            })
        }
    }

    pub(crate) fn active_windows(&self, now: tokio::time::Instant) -> crate::ModelWindows {
        let selected = self.active_window_value(now);
        crate::ModelWindows::new(selected, self.max_completion_tokens)
    }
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
            book: crate::windows::WindowBook::default(),
            sources: crate::windows::Sources::default(),
            active_window: None,
            active_source: None,
            active_generation: 0,
            active_model: String::new(),
            active_catalog_expires_at: None,
            active_runtime_expires_at: None,
            imported_seeds: std::collections::HashSet::new(),
            active_seed_source: None,
            active_auth_gen: None,
        }
    }
}

pub(crate) fn spawn_model_discovery(
    key: ProbeKey,
    mut config: SamplerConfig,
    client: SamplingHttpClient,
    discovery_tx: mpsc::UnboundedSender<SamplerCommand>,
    access: Option<Arc<GuardedAccess>>,
    bound: Option<Arc<PermitSnapshot>>,
) {
    let backend = config.api_backend;
    let provider_id = config.provider_scope.provider_id.clone();
    tokio::spawn(async move {
        let permit = match access.as_ref() {
            // A bind-triggered probe must use that exact source and share its
            // in-flight resolution, even if credentials rotate before polling.
            Some(access) => match access.begin_at(&config.provider_scope, key.generation, bound) {
                Ok(permit) if !access.stop.is_cancelled() && access.source.is_current(&permit) => {
                    Some(permit)
                }
                _ => {
                    let _ = discovery_tx.send(SamplerCommand::DiscoveryFinished {
                        key,
                        backend,
                        provider_id,
                        discovered: config,
                        batch: None,
                        discovered_windows: (None, None),
                        permit: None,
                    });
                    return;
                }
            },
            None => None,
        };
        let (batch, discovered_windows) =
            if let Some((access, permit)) = access.as_ref().zip(permit.as_ref()) {
                let endpoint_generation = config.generation;
                let (resolved, batch, discovered) = access
                    .resolve_config(permit.snapshot.clone(), &client)
                    .await;
                config = resolved;
                config.generation = endpoint_generation;
                (batch, discovered)
            } else {
                let batch = crate::models::discover_catalog_batch_with_client(&config, &client)
                    .await
                    .map(|fetched| (Arc::new(fetched), tokio::time::Instant::now()));
                let capabilities = batch
                    .as_ref()
                    .map(|(batch, _)| batch.active)
                    .unwrap_or_default();
                crate::models::apply_model_capabilities(&mut config, capabilities);
                (
                    batch,
                    (
                        (!config.context_window_overridden)
                            .then_some(capabilities.context_window)
                            .flatten(),
                        (!config.max_completion_tokens_overridden)
                            .then_some(capabilities.max_completion_tokens)
                            .flatten(),
                    ),
                )
            };
        let _ = discovery_tx.send(SamplerCommand::DiscoveryFinished {
            key,
            backend,
            provider_id,
            discovered: config,
            batch,
            discovered_windows,
            permit,
        });
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_model_recheck(
    key: ProbeKey,
    config: SamplerConfig,
    client: SamplingHttpClient,
    discovery_tx: mpsc::UnboundedSender<SamplerCommand>,
    access: Option<Arc<GuardedAccess>>,
    permit: Option<SamplingPermit>,
    stop: tokio_util::sync::CancellationToken,
) -> tokio::task::AbortHandle {
    let backend = config.api_backend;
    let provider_id = config.provider_scope.provider_id.clone();
    tokio::spawn(async move {
        let (discovered, batch, discovered_context) = if let Some(access) = access.as_ref() {
            let Some(permit) = permit.as_ref() else {
                let _ = discovery_tx.send(SamplerCommand::RecheckFinished {
                    key,
                    backend,
                    provider_id,
                    discovered: config,
                    batch: None,
                    discovered_context: None,
                    permit: None,
                });
                return;
            };
            let endpoint_generation = config.generation;
            let (mut resolved, batch, discovered_context) = tokio::select! {
                _ = stop.cancelled() => return,
                res = access.recheck_config(permit.snapshot.clone(), &client) => res,
            };
            resolved.generation = endpoint_generation;
            (resolved, batch, discovered_context)
        } else {
            let batch = tokio::select! {
                _ = stop.cancelled() => return,
                res = crate::models::discover_catalog_batch_with_client(&config, &client) => {
                    res.map(|fetched| (Arc::new(fetched), tokio::time::Instant::now()))
                }
            };
            let discovered_context = (!config.context_window_overridden)
                .then(|| {
                    batch
                        .as_ref()
                        .and_then(|(b, _)| b.active.context_window)
                        .filter(|&w| w > 0)
                })
                .flatten();
            (config, batch, discovered_context)
        };
        if stop.is_cancelled() {
            return;
        }
        let _ = discovery_tx.send(SamplerCommand::RecheckFinished {
            key,
            backend,
            provider_id,
            discovered,
            batch,
            discovered_context,
            permit,
        });
    })
    .abort_handle()
}

pub(crate) fn lock_endpoint(
    endpoint: &Mutex<Arc<EndpointUpdate>>,
) -> MutexGuard<'_, Arc<EndpointUpdate>> {
    endpoint
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn recv_ack(
    response: std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), EndpointUpdateFailure> {
    // A nested Tokio blocking_recv can consume a sibling session's only wake
    // on Runtime::block_on's thread. Keep this synchronous wait independent.
    tokio::task::block_in_place(|| response.recv())
        .map_err(|_| EndpointUpdateFailure::Unconfirmed)?
        .map_err(EndpointUpdateFailure::Rejected)
}

#[cfg(test)]
pub(crate) fn async_update_ack() -> (
    UpdateAck,
    impl std::future::Future<Output = Result<Result<(), String>, std::sync::mpsc::RecvError>>,
) {
    // Actor tests also drive commands directly on a single-thread runtime.
    let (ack, rx) = std::sync::mpsc::sync_channel(1);
    (ack, async move {
        tokio::task::spawn_blocking(move || rx.recv())
            .await
            .unwrap()
    })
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
        Self::spawn_inner(config, None, None)
    }

    /// Spawns a native sampler actor tagged with its configured route label so
    /// cached discovery windows stay isolated per route.
    pub fn spawn_named(config: SamplerConfig, route: String) -> Self {
        let route = (!route.is_empty()).then_some(route);
        Self::spawn_inner(config, route, None)
    }

    /// Opt-in connection authorization. Legacy submit is denied on this handle.
    /// Each root/child/queued turn calls `begin_turn` when it actually starts.
    pub fn spawn_with_access(config: SamplerConfig, access: Arc<dyn SamplingAccess>) -> Self {
        let route = (!config.provider_scope.provider_id.is_empty())
            .then(|| config.provider_scope.provider_id.clone());
        let access = Arc::new(GuardedAccess::new(access, config.provider_scope.clone()));
        Self::spawn_inner(config, route, Some(access))
    }

    fn spawn_inner(
        mut config: SamplerConfig,
        route: Option<String>,
        access: Option<Arc<GuardedAccess>>,
    ) -> Self {
        assert!(
            config.validate_provider_scope().is_ok(),
            "provider_scope must match api_backend and model"
        );
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(1024);
        let sink = SamplingSink::new(event_tx.clone());
        #[cfg(feature = "test-util")]
        let subscriptions = Arc::new(AtomicU32::new(0));
        let mut sources = crate::windows::Sources::default();
        let mut book = crate::windows::WindowBook::default();
        let route_label = route.as_deref().unwrap_or("");
        let seed = access
            .as_ref()
            .and_then(|guard| guard.source.directory_seed(&config.provider_scope));
        let auth = match access.as_ref() {
            Some(access) => crate::windows::AuthOrigin::Guarded {
                owner_id: access.owner_id(),
                generation: seed.as_ref().map(|s| s.auth_generation).unwrap_or(0),
                api_key: config.api_key.as_deref(),
            },
            None => crate::windows::AuthOrigin::Native {
                api_key: config.api_key.as_deref(),
            },
        };
        let fp = crate::windows::source_fingerprint(&crate::windows::SourceKeyInput::from_config(
            route_label,
            &config,
            auth,
        ));
        let source = sources
            .intern(route_label, fp)
            .expect("fresh source allocator");
        let mut imported_seeds = std::collections::HashSet::new();
        let mut active_seed_source = None;
        let mut active_auth_gen = None;
        if let Some(seed) = &seed {
            book.merge_seed(source, &seed.cards, seed.observed_at);
            imported_seeds.insert((source, seed.auth_generation));
            active_seed_source = Some(source);
            active_auth_gen = Some(seed.auth_generation);
        }
        let explicit = config
            .context_window_overridden
            .then_some(config.context_window);
        let now = tokio::time::Instant::now();
        let selected = book.get(source, &config.model, explicit, now);
        let first = crate::ModelWindows::new(selected, config.max_completion_tokens);
        config.context_window = first.context_window;
        let (active_catalog_expires_at, active_runtime_expires_at) =
            book.expiry_times(source, &config.model);
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: first.context_window,
            max_completion_tokens: config.max_completion_tokens,
            context_window_overridden: config.context_window_overridden,
            max_completion_tokens_overridden: config.max_completion_tokens_overridden,
            discovered_context_window: (!config.context_window_overridden)
                .then_some(selected.map(|v| v.tokens))
                .flatten(),
            discovered_max_completion_tokens: None,
            parallel_tool_calls: config.parallel_tool_calls,
            auto_compact_threshold_percent: config.auto_compact_threshold_percent,
            book,
            sources,
            active_window: selected,
            active_source: Some(source),
            active_generation: config.generation,
            active_model: config.model.clone(),
            active_catalog_expires_at,
            active_runtime_expires_at,
            imported_seeds,
            active_seed_source,
            active_auth_gen,
        }));
        let endpoint = Arc::new(Mutex::new(Arc::new(EndpointUpdate::from_config(&config))));
        let (windows_tx, _) = watch::channel(first);
        let client = sampling_client();
        tokio::spawn(actor::run(
            cmd_rx,
            cmd_tx.clone(),
            sink.clone(),
            runtime.clone(),
            windows_tx.clone(),
            client,
            config,
            route,
            access.clone(),
        ));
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
        let generation = self.runtime_config().active_generation;
        access.begin_at(&scope, generation, None)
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
                attempt: None,
            })
            .map_err(|_| SamplingAccessError::Unavailable)
    }

    /// Freeze the current non-secret window and output cap for `permit` without
    /// waiting for catalog discovery over the network.
    pub async fn bind_guarded_attempt(
        &self,
        permit: &SamplingPermit,
    ) -> Result<AttemptWindow, SamplingAccessError> {
        let access = self
            .access
            .as_ref()
            .ok_or(SamplingAccessError::OwnerMismatch)?;
        access.validate_submission(permit, permit.replay_scope())?;
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SamplerCommand::BindGuarded {
                permit: permit.snapshot.clone(),
                reply,
            })
            .map_err(|_| SamplingAccessError::Unavailable)?;
        rx.await.map_err(|_| SamplingAccessError::Unavailable)
    }

    /// Submit a guarded request bound to the window snapshot taken before preflight.
    pub fn submit_guarded_attempt(
        &self,
        permit: &SamplingPermit,
        attempt: &AttemptWindow,
        id: String,
        request: RequestPayload,
        estimate: Option<RequestTokenEstimate>,
    ) -> Result<(), SamplingAccessError> {
        self.validate_request_owner(&request)?;
        let access = self
            .access
            .as_ref()
            .ok_or(SamplingAccessError::OwnerMismatch)?;
        access.validate_submission(permit, &request.provider_scope)?;
        if request.model != permit.scope().model
            || &attempt.scope != permit.replay_scope()
            || attempt.scope != request.provider_scope
            || attempt.auth != Some(permit.auth_generation())
        {
            return Err(SamplingAccessError::ScopeMismatch);
        }
        let token_estimate = estimate.unwrap_or_else(|| estimate_request_token_budget(&request));
        self.cmd_tx
            .send(SamplerCommand::Submit {
                request_id: id,
                request,
                token_estimate,
                permit: Some(permit.snapshot.clone()),
                attempt: Some(attempt.clone()),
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
            || binding.attempt.scope != request.provider_scope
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
                attempt: binding.attempt,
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
                    attempt: None,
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
            attempt: None,
        });
    }

    /// Enable post-response discovery rechecks for root sessions. Default is off.
    pub fn enable_primary_recheck(&self) {
        let _ = self.cmd_tx.send(SamplerCommand::EnablePrimaryRecheck);
    }

    /// Record an accepted primary response from the root session without blocking.
    pub fn note_primary_success(&self, attempt: &AttemptWindow) {
        let _ = self.cmd_tx.send(SamplerCommand::PrimarySuccess {
            attempt: attempt.clone(),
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
        self.update_endpoint_inner(update, None, None)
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
        let scope = self.update_scope(&update, provider)?;
        self.update_endpoint_inner(
            update,
            scope,
            (!provider.is_empty()).then(|| provider.to_owned()),
        )
    }

    fn update_scope(
        &self,
        update: &EndpointUpdate,
        route: &str,
    ) -> Result<Option<ProviderScope>, EndpointUpdateFailure> {
        if self.access.is_none() || route.is_empty() {
            return Ok(None);
        }
        crate::derive_provider_scope(
            update.api_backend,
            Some(route),
            update.model.clone(),
            &update.base_url,
        )
        .map(Some)
        .map_err(|err| EndpointUpdateFailure::Rejected(err.to_string()))
    }

    pub fn try_update_prepared_route(
        &self,
        update: EndpointUpdate,
        route: &str,
        preview: RoutePreview,
    ) -> Result<(), EndpointUpdateFailure> {
        let scope = self.update_scope(&update, route)?;
        match self.submit_update(|ack| SamplerCommand::UpdatePreparedEndpoint {
            update,
            scope,
            route_name: (!route.is_empty()).then(|| route.to_owned()),
            endpoint: Arc::clone(&self.endpoint),
            preview,
            ack,
        }) {
            Err(EndpointUpdateFailure::Rejected(reason))
                if reason == "sampler route preview is stale" =>
            {
                Err(EndpointUpdateFailure::StalePreview)
            }
            result => result,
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
        self.update_endpoint_inner(update, Some(scope), None)
            .map_err(|error| error.to_string())
    }

    fn submit_update(
        &self,
        command: impl FnOnce(UpdateAck) -> SamplerCommand,
    ) -> Result<(), EndpointUpdateFailure> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
                return Err(EndpointUpdateFailure::Rejected(
                    "endpoint update requires the multi-thread runtime".into(),
                ));
            }
        }
        // One slot lets the actor acknowledge without waiting for the caller.
        let (ack, response) = std::sync::mpsc::sync_channel(1);
        self.cmd_tx
            .send(command(ack))
            .map_err(|_| EndpointUpdateFailure::Rejected("sampler channel closed".into()))?;
        recv_ack(response)
    }

    fn update_endpoint_inner(
        &self,
        update: EndpointUpdate,
        scope: Option<ProviderScope>,
        route_name: Option<String>,
    ) -> Result<(), EndpointUpdateFailure> {
        #[cfg(test)]
        let observed = update.clone();
        self.submit_update(|ack| SamplerCommand::UpdateEndpoint {
            update,
            scope,
            route_name,
            endpoint: Arc::clone(&self.endpoint),
            ack,
        })?;
        #[cfg(test)]
        {
            let hook = AFTER_ENDPOINT_ACK.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(&observed);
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
        self.submit_update(|ack| SamplerCommand::UpdateModel {
            model,
            context_window,
            max_completion_tokens,
            endpoint: Arc::clone(&self.endpoint),
            ack,
        })
        .map_err(|error| error.to_string())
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

    fn sync_directory_seed(&self, now: tokio::time::Instant) -> crate::ModelWindows {
        let Some(guard) = self.access.as_ref() else {
            return self.runtime_config().active_windows(now);
        };
        let scope = guard
            .scope
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let Some(seed) = guard.source.directory_seed(&scope) else {
            let rt = self.runtime_config();
            if rt.active_seed_source.is_some() && rt.active_source == rt.active_seed_source {
                let explicit = rt
                    .context_window_overridden
                    .then_some(rt.context_window)
                    .filter(|&w| w > 0)
                    .map(|tokens| crate::WindowValue {
                        tokens,
                        kind: crate::WindowKind::Explicit,
                    });
                return crate::ModelWindows::new(explicit, rt.max_completion_tokens);
            }
            return rt.active_windows(now);
        };
        let endpoint = self.with_current_endpoint(|ep| ep.clone());
        let (windows, publish) = {
            let mut rt = self.runtime_config();
            if rt.active_model != scope.model {
                return rt.active_windows(now);
            }
            let fp =
                crate::windows::source_fingerprint(&crate::windows::SourceKeyInput::from_endpoint(
                    &scope.provider_id,
                    &endpoint,
                    rt.active_generation,
                    crate::windows::AuthOrigin::Guarded {
                        owner_id: guard.owner_id(),
                        generation: seed.auth_generation,
                        api_key: endpoint.api_key.as_deref(),
                    },
                ));
            let Some(seed_source) = rt.sources.intern(&scope.provider_id, fp) else {
                return rt.active_windows(now);
            };
            let mut publish = false;
            if rt.active_auth_gen != Some(seed.auth_generation)
                || rt.active_seed_source == Some(seed_source)
            {
                let inserted = rt.import_directory_seed(seed_source, &seed);
                if inserted || rt.active_seed_source != Some(seed_source) {
                    let explicit = rt.context_window_overridden.then_some(rt.context_window);
                    let selected = rt.book.get(seed_source, &rt.active_model, explicit, now);
                    let (cat_exp, run_exp) = rt.book.expiry_times(seed_source, &rt.active_model);
                    let model_windows =
                        crate::ModelWindows::new(selected, rt.max_completion_tokens);
                    rt.context_window = model_windows.context_window;
                    rt.discovered_context_window = (!rt.context_window_overridden)
                        .then_some(selected.map(|v| v.tokens))
                        .flatten();
                    rt.active_window = selected;
                    rt.active_source = Some(seed_source);
                    rt.active_seed_source = Some(seed_source);
                    rt.active_auth_gen = Some(seed.auth_generation);
                    rt.active_catalog_expires_at = cat_exp;
                    rt.active_runtime_expires_at = run_exp;
                    publish = true;
                }
            }
            (rt.active_windows(now), publish)
        };
        if publish {
            publish_model_windows(&self.windows_tx, windows);
        }
        windows
    }

    pub fn active_windows(&self) -> crate::ModelWindows {
        let now = tokio::time::Instant::now();
        self.sync_directory_seed(now)
    }

    /// Effective authorization generation backing the active guarded window.
    ///
    /// Callers that need a consistent read must sample `active_windows()` first
    /// so an authorized directory seed is synchronized before reading this
    /// generation. Native samplers return `None`.
    pub fn active_auth_generation(&self) -> Option<u64> {
        self.runtime_config().active_auth_gen
    }

    /// Read-only window preview for `route` + `target` before endpoint commit.
    /// Does not intern sources, mutate the window book, or publish on the watch.
    pub fn preview_windows(&self, route: &str, target: &EndpointUpdate) -> RoutePreview {
        let endpoint_generation = self.runtime_config().active_generation.saturating_add(1);
        if self.access.is_none() && target.context_window_overridden {
            let explicit = (target.context_window > 0).then_some(crate::WindowValue {
                tokens: target.context_window,
                kind: crate::WindowKind::Explicit,
            });
            return RoutePreview {
                windows: crate::ModelWindows::new(explicit, target.max_completion_tokens),
                window_kind: Some(crate::WindowKind::Explicit),
                source: None,
                auth_generation: None,
                endpoint_generation,
                valid_until: None,
            };
        }
        let now = tokio::time::Instant::now();
        let dynamic_headers = target
            .header_values
            .may_resolve_credentials(&target.headers);
        if let Some(guard) = self.access.as_ref() {
            let guard_scope = guard
                .scope
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let target_scope = if !route.is_empty() {
                match crate::derive_provider_scope(
                    target.api_backend,
                    Some(route),
                    target.model.clone(),
                    &target.base_url,
                ) {
                    Ok(scope) => scope,
                    Err(_) => {
                        return RoutePreview {
                            windows: crate::ModelWindows::new(None, target.max_completion_tokens),
                            window_kind: None,
                            source: None,
                            auth_generation: None,
                            endpoint_generation,
                            valid_until: None,
                        };
                    }
                }
            } else {
                ProviderScope::new(
                    target.api_backend,
                    guard_scope.provider_id.clone(),
                    target.model.clone(),
                )
            };
            let seed = guard.source.directory_seed(&target_scope);
            let current_ep = seed
                .is_none()
                .then(|| self.with_current_endpoint(|ep| ep.clone()));
            let route_key = if !route.is_empty() {
                route
            } else {
                guard_scope.provider_id.as_str()
            };
            let rt = self.runtime_config();
            let next_auth = seed.as_ref().map(|s| s.auth_generation).or_else(|| {
                let ep = current_ep.as_ref()?;
                let current_scope = ProviderScope::new(
                    ep.api_backend,
                    guard_scope.provider_id.clone(),
                    ep.model.clone(),
                );
                (current_scope == target_scope && ep.api_key == target.api_key)
                    .then_some(rt.active_auth_gen)
                    .flatten()
            });
            let source = if dynamic_headers {
                None
            } else {
                let fp = crate::windows::source_fingerprint(
                    &crate::windows::SourceKeyInput::from_endpoint(
                        route_key,
                        target,
                        0,
                        crate::windows::AuthOrigin::Guarded {
                            owner_id: guard.owner_id(),
                            generation: next_auth.unwrap_or(0),
                            api_key: target.api_key.as_deref(),
                        },
                    ),
                );
                rt.sources.lookup(route_key, fp)
            };
            let seed_view = seed.as_ref().map(|s| (&s.cards, s.observed_at));
            // Explicit windows still commit against the guarded authorization generation.
            let explicit = target
                .context_window_overridden
                .then_some(target.context_window);
            let selected = rt
                .book
                .preview(source, &target.model, explicit, seed_view, now);
            let valid_until = selected.and_then(|window| match window.kind {
                crate::WindowKind::Catalog => source
                    .and_then(|source| rt.book.expiry_times(source, &target.model).0)
                    .or_else(|| {
                        seed.as_ref()
                            .and_then(|seed| seed.observed_at.checked_add(crate::windows::TTL))
                    }),
                crate::WindowKind::Runtime => {
                    source.and_then(|source| rt.book.expiry_times(source, &target.model).1)
                }
                crate::WindowKind::Explicit => None,
            });
            return RoutePreview {
                windows: crate::ModelWindows::new(selected, target.max_completion_tokens),
                window_kind: selected.map(|window| window.kind),
                source,
                auth_generation: next_auth,
                endpoint_generation,
                valid_until,
            };
        }
        if route.is_empty() || dynamic_headers {
            return RoutePreview {
                windows: crate::ModelWindows::new(None, target.max_completion_tokens),
                window_kind: None,
                source: None,
                auth_generation: None,
                endpoint_generation,
                valid_until: None,
            };
        }
        let rt = self.runtime_config();
        let fp =
            crate::windows::source_fingerprint(&crate::windows::SourceKeyInput::from_endpoint(
                route,
                target,
                0,
                crate::windows::AuthOrigin::Native {
                    api_key: target.api_key.as_deref(),
                },
            ));
        let source = rt.sources.lookup(route, fp);
        let selected = rt.book.preview(source, &target.model, None, None, now);
        let valid_until = selected.and_then(|window| match window.kind {
            crate::WindowKind::Catalog => {
                source.and_then(|source| rt.book.expiry_times(source, &target.model).0)
            }
            crate::WindowKind::Runtime => {
                source.and_then(|source| rt.book.expiry_times(source, &target.model).1)
            }
            crate::WindowKind::Explicit => None,
        });
        RoutePreview {
            windows: crate::ModelWindows::new(selected, target.max_completion_tokens),
            window_kind: selected.map(|window| window.kind),
            source,
            auth_generation: None,
            endpoint_generation,
            valid_until,
        }
    }

    pub fn preview_model_windows(
        &self,
        route: &str,
        target: &EndpointUpdate,
    ) -> crate::ModelWindows {
        self.preview_windows(route, target).windows
    }

    pub fn known_context_window(&self) -> Option<u64> {
        self.active_windows().known()
    }

    pub fn context_window(&self) -> u64 {
        self.active_windows().context_window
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
    pub fn model_windows(&self) -> watch::Receiver<crate::ModelWindows> {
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
        let windows = {
            let now = tokio::time::Instant::now();
            let mut runtime = lock_runtime(&self.runtime);
            runtime.context_window = context_window;
            runtime.max_completion_tokens = max_completion_tokens;
            if !runtime.context_window_overridden {
                runtime.discovered_context_window = (context_window > 0).then_some(context_window);
                let card = crate::WindowCard {
                    catalog: (context_window > 0).then_some(context_window),
                    ..Default::default()
                };
                if let Some(source) = runtime.active_source {
                    let model = runtime.active_model.clone();
                    runtime.book.merge(source, &model, card, now);
                    let (cat_exp, run_exp) = runtime.book.expiry_times(source, &model);
                    runtime.active_catalog_expires_at = cat_exp;
                    runtime.active_runtime_expires_at = run_exp;
                    runtime.active_window = runtime.book.get(source, &model, None, now);
                } else {
                    runtime.active_window = (context_window > 0).then_some(crate::WindowValue {
                        tokens: context_window,
                        kind: crate::WindowKind::Catalog,
                    });
                    runtime.active_catalog_expires_at = now.checked_add(crate::windows::TTL);
                }
            } else {
                runtime.active_window = (context_window > 0).then_some(crate::WindowValue {
                    tokens: context_window,
                    kind: crate::WindowKind::Explicit,
                });
            }
            if !runtime.max_completion_tokens_overridden {
                runtime.discovered_max_completion_tokens =
                    (max_completion_tokens > 0).then_some(max_completion_tokens);
            }
            runtime.active_windows(now)
        };
        publish_model_windows(&self.windows_tx, windows);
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
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synchronous_endpoint_ack_does_not_enter_a_nested_executor() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        tx.send(Ok(())).unwrap();
        futures::executor::block_on(async { recv_ack(rx).unwrap() });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn endpoint_ack_preserves_a_pending_wake_on_the_runtime_thread() {
        use std::task::Poll;

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut pending = Some((tx, rx));
        let caller = std::future::poll_fn(|cx| {
            let Some((tx, rx)) = pending.take() else {
                return Poll::Ready(());
            };
            // A sibling task became ready in this same poll. Its wake is the
            // only thing that will drive the next poll of the session driver.
            cx.waker().wake_by_ref();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                tx.send(Ok(())).unwrap();
            });
            recv_ack(rx).unwrap();
            Poll::Pending
        });
        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("endpoint ACK consumed the caller's wake"),
            () = caller => {}
        }
    }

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
        update.context_window_overridden = true;
        let (first_ack, first_rx) = async_update_ack();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                route_name: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack: first_ack,
            })
            .unwrap_or_else(|_| panic!("actor unavailable"));
        let mut invalid = update;
        invalid.base_url = "invalid URL".into();
        let (second_ack, second_rx) = async_update_ack();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: invalid,
                scope: None,
                route_name: None,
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
        first.context_window_overridden = true;
        let mut second = first.clone();
        second.model = "sampler-order-second".into();
        second.context_window = 222_222;
        second.context_window_overridden = true;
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
        update.context_window_overridden = true;
        let (ack, receiver) = async_update_ack();
        drop(receiver);
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                route_name: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack,
            })
            .unwrap_or_else(|_| panic!("actor unavailable"));

        // The rejected command is a FIFO barrier; it must not change either
        // the successfully applied endpoint or the runtime window.
        let mut invalid = update.clone();
        invalid.base_url = "invalid URL".into();
        let (ack, receiver) = async_update_ack();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: invalid,
                scope: None,
                route_name: None,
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
        update.context_window_overridden = true;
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
        next.context_window_overridden = true;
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
        let (ack, receiver) = async_update_ack();
        drop(receiver);
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                route_name: None,
                endpoint: Arc::clone(&handle.endpoint),
                ack,
            })
            .unwrap_or_else(|_| panic!("scripted actor unavailable"));
        let (barrier_ack, barrier) = async_update_ack();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope: None,
                route_name: None,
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
        let (ack, receiver) = async_update_ack();
        handle
            .cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: rejected,
                scope: None,
                route_name: None,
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepared_route_rejects_expired_preview_without_applying_endpoint() {
        let handle = SamplerHandle::spawn(sampler_config(ProviderScope::new(
            ApiBackend::Responses,
            "provider",
            "expected-model",
        )));
        let mut target = handle.current_endpoint();
        target.model = "prepared-target".into();
        let mut preview = handle.preview_windows("", &target);
        preview.valid_until = Some(tokio::time::Instant::now() - Duration::from_secs(1));
        let result = tokio::task::spawn_blocking(move || {
            handle.try_update_prepared_route(target, "", preview)
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(EndpointUpdateFailure::StalePreview)));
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
        let (windows_tx, _) = watch::channel(crate::ModelWindows::new(
            None,
            DEFAULT_MAX_COMPLETION_TOKENS,
        ));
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
    async fn update_model_from_a_plain_thread_returns_after_publication() {
        let (handle, _probe) = crate::scripted::scripted_handle(Vec::new());
        let target = handle.clone();
        std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            target.update_model("plain".into(), None, None).unwrap();
            assert_eq!(target.model(), "plain");
        })
        .join()
        .unwrap();
        assert_eq!(handle.model(), "plain");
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
