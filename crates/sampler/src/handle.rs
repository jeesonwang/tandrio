use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use protocol::ConversationRequest;
use tokio::sync::{broadcast, mpsc};

use crate::actor;
use crate::budget::{estimate_request_token_budget, RequestTokenEstimate};
use crate::config::{
    SamplerConfig, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_MAX_COMPLETION_TOKENS,
};
use crate::events::SamplingEvent;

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
        config: SamplerConfig,
    },
    UpdateModel {
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
    },
}

/// Handle for a background sampler actor.
///
/// The handle is the primary entry point for submitting sampling requests,
/// canceling in-flight work, and subscribing to event notifications emitted by
/// the sampler.
#[derive(Clone)]
pub struct SamplerHandle {
    pub(crate) cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
    pub(crate) event_tx: broadcast::Sender<SamplingEvent>,
    pub(crate) subscriptions: Arc<AtomicU32>,
    pub(crate) runtime: Arc<Mutex<SamplerRuntimeConfig>>,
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
) {
    tokio::spawn(async move {
        crate::models::apply_discovered_model_capabilities_with_client(&mut config, &client).await;
        let _ = discovery_tx.send(SamplerCommand::DiscoveryFinished { config });
    });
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
            auto_compact_threshold_percent: config.auto_compact_threshold_percent,
        }));
        let client = reqwest::Client::new();
        tokio::spawn(actor::run(
            cmd_rx,
            cmd_tx.clone(),
            event_tx.clone(),
            runtime.clone(),
            client.clone(),
        ));
        spawn_model_discovery(config, client, cmd_tx.clone());
        Self {
            cmd_tx,
            event_tx,
            subscriptions,
            runtime,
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

    /// Updates the model used for subsequent sampling requests.
    pub fn update_model(
        &self,
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
    ) {
        let _ = self.cmd_tx.send(SamplerCommand::UpdateModel {
            model,
            context_window,
            max_completion_tokens,
        });
    }

    /// Subscribes to sampler events and returns a broadcast receiver.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SamplingEvent> {
        self.subscriptions.fetch_add(1, Ordering::SeqCst);
        self.event_tx.subscribe()
    }

    pub fn context_window(&self) -> u64 {
        self.runtime_config().context_window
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
        let handle = SamplerHandle {
            cmd_tx,
            event_tx,
            subscriptions: Arc::new(AtomicU32::new(0)),
            runtime: runtime.clone(),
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
}
