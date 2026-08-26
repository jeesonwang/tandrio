mod actor;
mod commands;
mod compact;
mod events;
mod handle;
mod rewind_cmd;
pub mod rewind_state;
mod spawn;
mod stationarity;
pub mod tool_calls;
pub mod turn;

pub use commands::{RewindReport, SessionCommand, TurnOutcome};
pub use events::{
    session_event_channel, SessionEvent, SessionEventReceiver, SessionEventSender,
    SessionOperation, SubscribeError,
};
pub use handle::SessionHandle;
pub use rewind_state::RewindState;
pub(crate) use spawn::spawn;

use std::path::PathBuf;
use std::sync::Arc;

use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{SamplerHandle, SamplingEvent};
use nanobuild_tools::{PermissionHandle, SessionPolicy, ToolBridge};
use nanobuild_types::ProviderScope;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub type SharedSamplerEvents =
    Arc<tokio::sync::Mutex<tokio::sync::broadcast::Receiver<SamplingEvent>>>;

#[derive(Clone)]
pub struct TurnCtx {
    /// Handle used to submit sampling requests.
    pub sampler: SamplerHandle,
    /// Shared receiver for sampler events produced during the turn.
    pub sampler_events: SharedSamplerEvents,
    /// Identifier of the request currently being processed, when present.
    pub current_request_id: Arc<std::sync::Mutex<Option<String>>>,
    /// Handle for reading and updating the chat state.
    pub chat: ChatStateHandle,
    /// Bridge used to dispatch tool calls.
    pub bridge: Arc<ToolBridge>,
    /// Permission handler used to authorize sensitive operations.
    pub permission: Arc<dyn PermissionHandle>,
    /// Working directory for the session.
    pub cwd: PathBuf,
    /// Provider configuration scope for the session.
    pub provider_scope: ProviderScope,
    /// Policy governing which session operations are allowed.
    pub policy: SessionPolicy,
    /// Channel used to publish session events.
    pub events: SessionEventSender,
    /// Maximum number of turns allowed, when configured.
    pub max_turns: Option<u32>,
    /// Shared state used to coordinate rewind operations.
    pub rewind: Arc<RewindState>,
}

pub struct RunningTurn {
    pub prompt_id: String,
    pub prompt_reply: Option<oneshot::Sender<TurnOutcome>>,
    pub cancel: CancellationToken,
    pub supervisor_join: JoinHandle<()>,
    pub worker_abort: tokio::task::AbortHandle,
    pub cancel_acks: Vec<oneshot::Sender<()>>,
}

impl TurnCtx {
    pub(crate) async fn emit_usage(&self) {
        let Ok(items) = self.chat.items().await else {
            return;
        };
        let Ok(ledger) = self.chat.usage_snapshot().await else {
            return;
        };
        let used = ledger.effective_input_tokens(nanobuild_chat::estimate_items_tokens(&items));
        let _ = self.events.send(SessionEvent::Usage { used_tokens: used });
    }
}
