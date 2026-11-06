use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use protocol::{ApiBackend, AuthScheme, ConversationRequest};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::actor;
use crate::budget::{estimate_request_token_budget, RequestTokenEstimate};
use crate::client::sampling_client;
use crate::config::{
    SamplerConfig, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_MAX_COMPLETION_TOKENS,
};
use crate::events::SamplingEvent;

/// Absolute endpoint replacement. Omitted model windows are already resolved to
/// the built-in defaults with their override flags cleared.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub parallel_tool_calls: Option<bool>,
    pub parallel_tool_calls_overridden: bool,
    pub model_discovery: bool,
    pub models_url: Option<String>,
    pub models_inherit_request_config: bool,
    pub include_stream_options: bool,
    pub accepts_images: bool,
}

impl EndpointUpdate {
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
            include_stream_options: config.include_stream_options,
            accepts_images: config.accepts_images,
        }
    }
}

pub(crate) enum SamplerCommand {
    Submit {
        request_id: String,
        request: ConversationRequest,
        token_estimate: RequestTokenEstimate,
    },
    Cancel {
        request_id: String,
    },
    RequestFinished {
        request_id: String,
    },
    DiscoveryFinished {
        generation: u64,
        backend: ApiBackend,
        provider_id: String,
        model: String,
        discovered: SamplerConfig,
    },
    UpdateEndpoint {
        update: EndpointUpdate,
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
    pub(crate) cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    pub(crate) event_tx: broadcast::Sender<SamplingEvent>,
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
            cmd_tx: self.cmd_tx.clone(),
            event_tx: self.event_tx.clone(),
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
    pub parallel_tool_calls: Option<bool>,
    pub auto_compact_threshold_percent: u8,
}

impl Default for SamplerRuntimeConfig {
    fn default() -> Self {
        Self {
            context_window: DEFAULT_CONTEXT_WINDOW,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            parallel_tool_calls: None,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
        }
    }
}

pub(crate) fn spawn_model_discovery(
    mut config: SamplerConfig,
    client: reqwest::Client,
    discovery_tx: mpsc::UnboundedSender<SamplerCommand>,
) {
    let generation = config.generation;
    let backend = config.api_backend;
    let provider_id = config.provider_scope.provider_id.clone();
    let model = config.model.clone();
    tokio::spawn(async move {
        crate::models::apply_discovered_model_capabilities_with_client(&mut config, &client).await;
        let _ = discovery_tx.send(SamplerCommand::DiscoveryFinished {
            generation,
            backend,
            provider_id,
            model,
            discovered: config,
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
        assert!(
            config.validate_provider_scope().is_ok(),
            "provider_scope must match api_backend and model"
        );
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(1024);
        let subscriptions = Arc::new(AtomicU32::new(0));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: config.context_window,
            max_completion_tokens: config.max_completion_tokens,
            parallel_tool_calls: config.parallel_tool_calls,
            auto_compact_threshold_percent: config.auto_compact_threshold_percent,
        }));
        let endpoint = Arc::new(Mutex::new(EndpointUpdate::from_config(&config)));
        let (windows_tx, _) = watch::channel((config.context_window, config.max_completion_tokens));
        let client = sampling_client();
        tokio::spawn(actor::run(
            cmd_rx,
            cmd_tx.clone(),
            event_tx.clone(),
            runtime.clone(),
            windows_tx.clone(),
            client.clone(),
        ));
        spawn_model_discovery(config, client, cmd_tx.clone());
        Self {
            cmd_tx,
            event_tx,
            subscriptions,
            runtime,
            endpoint,
            windows_tx,
            external: SamplerExternal::one(),
        }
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
        request: ConversationRequest,
        token_estimate: RequestTokenEstimate,
    ) {
        let _ = self.cmd_tx.send(SamplerCommand::Submit {
            request_id,
            request,
            token_estimate,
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
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
                return Err("endpoint update requires the multi-thread runtime".to_string());
            }
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(SamplerCommand::UpdateEndpoint {
                update: update.clone(),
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
        update.parallel_tool_calls = None;
        update.parallel_tool_calls_overridden = false;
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

    /// Endpoint last confirmed by `spawn` or `update_endpoint`.
    pub fn current_endpoint(&self) -> EndpointUpdate {
        lock_endpoint(&self.endpoint).clone()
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
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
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
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig::default()));
        let (windows_tx, _) =
            watch::channel((DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_COMPLETION_TOKENS));
        let handle = SamplerHandle {
            cmd_tx,
            event_tx,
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
