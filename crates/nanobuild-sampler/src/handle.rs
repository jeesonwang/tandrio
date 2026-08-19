use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use nanobuild_types::ConversationRequest;
use tokio::sync::{broadcast, mpsc};

use crate::actor;
use crate::config::SamplerConfig;
use crate::events::SamplingEvent;

pub(crate) enum SamplerCommand {
    Submit {
        request_id: String,
        request: ConversationRequest,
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
}

impl SamplerHandle {
    /// Spawns a new sampler actor with the provided configuration and returns a
    /// handle to interact with it.
    pub fn spawn(config: SamplerConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(1024);
        let subscriptions = Arc::new(AtomicU32::new(0));
        tokio::spawn(actor::run(config, cmd_rx, cmd_tx.clone(), event_tx.clone()));
        Self {
            cmd_tx,
            event_tx,
            subscriptions,
        }
    }

    /// Queues a new sampling request for the sampler.
    pub fn submit(&self, request_id: String, request: ConversationRequest) {
        let _ = self.cmd_tx.send(SamplerCommand::Submit {
            request_id,
            request,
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
}
