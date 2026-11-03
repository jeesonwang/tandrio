use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use protocol::{ApiBackend, AuthScheme, ConversationRequest, ProviderScope, RequestPayload};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::access::{
    GuardedAccess, PermitSnapshot, SamplingAccess, SamplingAccessError, SamplingPermit,
};
use crate::actor;
use crate::budget::{estimate_request_token_budget, RequestTokenEstimate};
use crate::client::sampling_client;
use crate::config::{
    SamplerConfig, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_MAX_COMPLETION_TOKENS,
};
use crate::delivery::SamplingSink;
use crate::events::SamplingEvent;

/// Per-turn sampling authority. Native and guarded are explicit; neither is `Option`.
pub enum TurnSampling {
    Native,
    Guarded(SamplingPermit),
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
    pub query_params: Vec<(String, String)>,
    pub model: String,
    pub context_window: u64,
    pub max_completion_tokens: u32,
    pub context_window_overridden: bool,
    pub max_completion_tokens_overridden: bool,
    pub model_discovery: bool,
    pub models_url: Option<String>,
    pub models_inherit_request_config: bool,
    pub include_stream_options: bool,
    pub accepts_images: bool,
}

impl std::fmt::Debug for EndpointUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EndpointUpdate(<redacted>)")
    }
}

impl EndpointUpdate {
    pub(crate) fn from_config(config: &SamplerConfig) -> Self {
        Self {
            base_url: config.base_url.clone(),
            api_key: config.api_key.clone(),
            api_backend: config.api_backend,
            auth_scheme: config.auth_scheme,
            headers: config.headers.clone(),
            query_params: config.query_params.clone(),
            model: config.model.clone(),
            context_window: config.context_window,
            max_completion_tokens: config.max_completion_tokens,
            context_window_overridden: config.context_window_overridden,
            max_completion_tokens_overridden: config.max_completion_tokens_overridden,
            model_discovery: config.model_discovery,
            models_url: config.models_url.clone(),
            models_inherit_request_config: config.models_inherit_request_config,
            include_stream_options: config.include_stream_options,
            accepts_images: config.accepts_images,
        }
    }
}

pub(crate) enum SamplerCommand {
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
        request_id: String,
        request: RequestPayload,
        token_estimate: RequestTokenEstimate,
        config: SamplerConfig,
        permit: Arc<PermitSnapshot>,
        endpoint_generation: u64,
    },
    DiscoveryFinished {
        generation: u64,
        backend: ApiBackend,
        provider_id: String,
        model: String,
        discovered: SamplerConfig,
        permit: Option<SamplingPermit>,
    },
    UpdateEndpoint {
        update: EndpointUpdate,
        scope: Option<ProviderScope>,
        ack: oneshot::Sender<Result<(), String>>,
    },
    /// Last external handle dropped. Exit even though this actor holds a sender.
    Stop,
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
    pub(crate) subscriptions: Arc<AtomicU32>,
    pub(crate) runtime: Arc<Mutex<SamplerRuntimeConfig>>,
    pub(crate) endpoint: Arc<Mutex<EndpointUpdate>>,
    /// Keeps the watch open for `model_windows` subscribers. The actor publishes
    /// through its own clone of this sender.
    pub(crate) windows_tx: watch::Sender<(u64, u32)>,
    pub(crate) external: Arc<SamplerExternal>,
}

impl Clone for SamplerHandle {
    fn clone(&self) -> Self {
        self.external.live.fetch_add(1, Ordering::SeqCst);
        Self {
            access: self.access.clone(),
            cmd_tx: self.cmd_tx.clone(),
            event_tx: self.event_tx.clone(),
            sink: self.sink.clone(),
            subscriptions: Arc::clone(&self.subscriptions),
            runtime: Arc::clone(&self.runtime),
            endpoint: Arc::clone(&self.endpoint),
            windows_tx: self.windows_tx.clone(),
            external: Arc::clone(&self.external),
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
    pub auto_compact_threshold_percent: u8,
}

impl Default for SamplerRuntimeConfig {
    fn default() -> Self {
        Self {
            context_window: DEFAULT_CONTEXT_WINDOW,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
        }
    }
}

pub(crate) fn spawn_model_discovery(
    mut config: SamplerConfig,
    client: reqwest::Client,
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
        if let Some((access, permit)) = access.as_ref().zip(permit.as_ref()) {
            let endpoint_generation = config.generation;
            config = access
                .resolve_config(permit.snapshot.clone(), &client)
                .await;
            config.generation = endpoint_generation;
        } else {
            crate::models::apply_discovered_model_capabilities_with_client(&mut config, &client)
                .await;
        }
        let _ = discovery_tx.send(SamplerCommand::DiscoveryFinished {
            generation,
            backend,
            provider_id,
            model,
            discovered: config,
            permit,
        });
    });
}

pub(crate) fn lock_endpoint(endpoint: &Mutex<EndpointUpdate>) -> MutexGuard<'_, EndpointUpdate> {
    endpoint
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn recv_ack(ack_rx: oneshot::Receiver<Result<(), String>>) -> Result<(), String> {
    let waited = match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(|| ack_rx.blocking_recv()),
        Err(_) => ack_rx.blocking_recv(),
    };
    waited.unwrap_or_else(|_| Err("sampler channel closed".to_string()))
}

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
        let subscriptions = Arc::new(AtomicU32::new(0));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: config.context_window,
            max_completion_tokens: config.max_completion_tokens,
            auto_compact_threshold_percent: config.auto_compact_threshold_percent,
        }));
        let endpoint = Arc::new(Mutex::new(EndpointUpdate::from_config(&config)));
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
            subscriptions,
            runtime,
            endpoint,
            windows_tx,
            external: SamplerExternal::one(),
        }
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

    /// Replaces the live endpoint and waits until the actor has applied it.
    /// `Err` leaves the previous endpoint current. A current-thread runtime
    /// cannot wait for the ack, so that case fails before the command is sent.
    pub fn update_endpoint(&self, update: EndpointUpdate) -> Result<(), String> {
        self.update_endpoint_inner(update, None)
    }

    /// Switch a named route. Guarded authorization uses the route name;
    /// unguarded replay state remains scoped to the actual endpoint.
    pub fn update_endpoint_for_route(
        &self,
        update: EndpointUpdate,
        provider: &str,
    ) -> Result<(), String> {
        if self.access.is_some() && !provider.is_empty() {
            let scope = crate::derive_provider_scope(
                update.api_backend,
                Some(provider),
                update.model.clone(),
                &update.base_url,
            )
            .map_err(|err| err.to_string())?;
            self.update_endpoint_scoped(update, scope)
        } else {
            self.update_endpoint(update)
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
    }

    fn update_endpoint_inner(
        &self,
        update: EndpointUpdate,
        scope: Option<ProviderScope>,
    ) -> Result<(), String> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
                return Err("endpoint update requires the multi-thread runtime".to_string());
            }
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
                scope,
                ack: ack_tx,
            })
            .map_err(|_| "sampler channel closed".to_string())?;
        recv_ack(ack_rx)?;
        *lock_endpoint(&self.endpoint) = update;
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
        let mut update = lock_endpoint(&self.endpoint).clone();
        update.model = model;
        match context_window {
            Some(context_window) => {
                update.context_window = context_window;
                update.context_window_overridden = true;
            }
            None => {
                update.context_window = DEFAULT_CONTEXT_WINDOW;
                update.context_window_overridden = false;
            }
        }
        match max_completion_tokens {
            Some(max_completion_tokens) => {
                update.max_completion_tokens = max_completion_tokens;
                update.max_completion_tokens_overridden = true;
            }
            None => {
                update.max_completion_tokens = DEFAULT_MAX_COMPLETION_TOKENS;
                update.max_completion_tokens_overridden = false;
            }
        }
        self.update_endpoint(update)
    }

    /// Subscribes to sampler events and returns a broadcast receiver.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SamplingEvent> {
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

    /// Runtime context window and max output. Discovery publishes here without
    /// rewriting the endpoint last confirmed by `update_endpoint`.
    ///
    /// The receiver starts at the current value (`borrow` sees it; `changed`
    /// waits for the next publish).
    pub fn model_windows(&self) -> watch::Receiver<(u64, u32)> {
        self.windows_tx.subscribe()
    }

    /// Test stand-in for a discovery merge: runtime windows only.
    #[cfg(feature = "test-util")]
    pub fn test_set_runtime_windows(&self, context_window: u64, max_completion_tokens: u32) {
        {
            let mut runtime = lock_runtime(&self.runtime);
            runtime.context_window = context_window;
            runtime.max_completion_tokens = max_completion_tokens;
        }
        publish_model_windows(&self.windows_tx, context_window, max_completion_tokens);
    }

    /// Borrow the confirmed endpoint without cloning its private strings.
    /// The callback is synchronous and must not re-enter endpoint mutation.
    pub fn with_current_endpoint<R>(&self, inspect: impl FnOnce(&EndpointUpdate) -> R) -> R {
        inspect(&lock_endpoint(&self.endpoint))
    }

    /// Endpoint last confirmed by `spawn` or `update_endpoint`.
    pub fn current_endpoint(&self) -> EndpointUpdate {
        lock_endpoint(&self.endpoint).clone()
    }

    pub fn accepts_images(&self) -> bool {
        lock_endpoint(&self.endpoint).accepts_images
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

    fn sampler_config(provider_scope: ProviderScope) -> SamplerConfig {
        SamplerConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: None,
            model: "expected-model".into(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            query_params: Vec::new(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            max_completion_tokens_overridden: false,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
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
            subscriptions: Arc::new(AtomicU32::new(0)),
            runtime: runtime.clone(),
            endpoint: Arc::new(Mutex::new(EndpointUpdate::from_config(&sampler_config(
                ProviderScope::new(ApiBackend::Responses, "provider", "expected-model"),
            )))),
            windows_tx,
            external: SamplerExternal::one(),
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
}
