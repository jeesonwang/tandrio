use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use nanobuild_types::{ConversationRequest, ResponseModelMetadata};
use tokio::sync::{broadcast, mpsc};

use crate::actor;
use crate::config::{
    SamplerConfig, DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_MAX_COMPLETION_TOKENS,
};
use crate::events::SamplingEvent;

pub(crate) enum SamplerCommand {
    Submit {
        request_id: String,
        request: ConversationRequest,
        max_completion_tokens: u32,
    },
    Cancel {
        request_id: String,
    },
    RequestFinished {
        request_id: String,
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
    pub context_window_overridden: bool,
    pub max_completion_tokens: u32,
    pub auto_compact_threshold_percent: u8,
}

impl Default for SamplerRuntimeConfig {
    fn default() -> Self {
        Self {
            context_window: DEFAULT_CONTEXT_WINDOW,
            context_window_overridden: false,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
        }
    }
}

impl SamplerHandle {
    fn runtime_config(&self) -> MutexGuard<'_, SamplerRuntimeConfig> {
        self.runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Spawns a new sampler actor with the provided configuration and returns a
    /// handle to interact with it.
    pub fn spawn(config: SamplerConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(1024);
        let subscriptions = Arc::new(AtomicU32::new(0));
        let runtime = Arc::new(Mutex::new(SamplerRuntimeConfig {
            context_window: config.context_window,
            context_window_overridden: config.context_window_overridden,
            max_completion_tokens: config.max_completion_tokens,
            auto_compact_threshold_percent: config.auto_compact_threshold_percent,
        }));
        tokio::spawn(actor::run(config, cmd_rx, cmd_tx.clone(), event_tx.clone()));
        Self {
            cmd_tx,
            event_tx,
            subscriptions,
            runtime,
        }
    }

    /// Queues a new sampling request for the sampler.
    pub fn submit(&self, request_id: String, request: ConversationRequest) {
        let max_completion_tokens = self.runtime_config().max_completion_tokens;
        let _ = self.cmd_tx.send(SamplerCommand::Submit {
            request_id,
            request,
            max_completion_tokens,
        });
    }

    /// Requests cancellation for a previously submitted sampling job.
    pub fn cancel(&self, request_id: &str) {
        let _ = self.cmd_tx.send(SamplerCommand::Cancel {
            request_id: request_id.to_string(),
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

    pub fn apply_model_metadata(
        &self,
        metadata: &ResponseModelMetadata,
        allow_context_window_downgrade: bool,
    ) {
        let mut runtime = self.runtime_config();
        if let Some(context_window) = metadata.context_window.filter(|value| *value > 0) {
            if !runtime.context_window_overridden
                && (allow_context_window_downgrade || context_window > runtime.context_window)
            {
                runtime.context_window = context_window;
            }
        }
        if let Some(max_completion_tokens) =
            metadata.max_completion_tokens.filter(|value| *value > 0)
        {
            runtime.max_completion_tokens = max_completion_tokens;
        }
    }
}

#[cfg(test)]
mod tests {
    use nanobuild_types::{ApiBackend, AuthScheme};

    use super::*;

    fn config(context_window: u64, context_window_overridden: bool) -> SamplerConfig {
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: "test-key".into(),
            model: "grok-4".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            context_window,
            context_window_overridden,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
        }
    }

    #[tokio::test]
    async fn explicit_context_window_ignores_response_header_changes() {
        let handle = SamplerHandle::spawn(config(128_000, true));

        handle.apply_model_metadata(
            &ResponseModelMetadata {
                context_window: Some(256_000),
                max_completion_tokens: None,
            },
            false,
        );
        handle.apply_model_metadata(
            &ResponseModelMetadata {
                context_window: Some(64_000),
                max_completion_tokens: None,
            },
            true,
        );

        assert_eq!(handle.context_window(), 128_000);
    }

    #[tokio::test]
    async fn model_default_context_window_still_accepts_header_updates() {
        let handle = SamplerHandle::spawn(config(128_000, false));

        handle.apply_model_metadata(
            &ResponseModelMetadata {
                context_window: Some(256_000),
                max_completion_tokens: None,
            },
            false,
        );
        assert_eq!(handle.context_window(), 256_000);

        handle.apply_model_metadata(
            &ResponseModelMetadata {
                context_window: Some(64_000),
                max_completion_tokens: None,
            },
            true,
        );
        assert_eq!(handle.context_window(), 64_000);
    }

    #[tokio::test]
    async fn runtime_config_recovers_after_mutex_poisoning() {
        let handle = SamplerHandle::spawn(config(128_000, false));
        let runtime = handle.runtime.clone();
        let poisoned = std::panic::catch_unwind(move || {
            let _guard = runtime.lock().unwrap();
            panic!("poison runtime config");
        });
        assert!(poisoned.is_err());

        handle.apply_model_metadata(
            &ResponseModelMetadata {
                context_window: Some(256_000),
                max_completion_tokens: Some(16_384),
            },
            false,
        );

        assert_eq!(handle.context_window(), 256_000);
        assert_eq!(handle.max_completion_tokens(), 16_384);
        assert_eq!(
            handle.auto_compact_threshold_percent(),
            DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT
        );
    }
}
