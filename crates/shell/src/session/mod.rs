mod actor;
mod changes;
mod client_prompt;
mod commands;
mod compact;
mod config_commit;
pub use config_commit::config_save_fault;
pub use config_commit::CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED;
pub use config_commit::{CommittedConfig, PermissionMode, SessionConfigChange};
mod compact_policy;
mod event_identity;
mod events;
pub(crate) use events::{discard_unforwarded_terminal, event_payload_bytes};
mod processing;
pub use processing::{
    ChildCompletionAdmission, EventPresentation, EventProcessingAdmission, EventProcessingEstimate,
    EventRetainedOwner, PresentationAssociation, PresentationSource,
};
mod handle;
mod mentions;
mod rewind_cmd;
pub mod rewind_state;
mod route_bind;
#[cfg(test)]
mod route_tests;
mod spawn;
mod stationarity;
mod steer;
pub mod tool_calls;
pub mod turn;

pub use changes::{ChangesError, ChangesLedger};
pub use client_prompt::ClientSubmission;
#[cfg(feature = "test-local-accepted")]
pub use commands::LocalAcceptedSnapshot;
pub use commands::{
    merge_pending_transition, ExtensionOperationKind, FollowUpRoute, LiveRouteConfig,
    NoticeCallback, PendingTurnTransition, RestoredQueueItem, RewindReport, RouteCatalogOrigins,
    RouteConfigSnapshot, RouteOriginBinding, RouteSnapshot, SessionCommand, SteerLease,
    SteerPayload, SteerResolveReason, TurnKey, TurnOutcome, TurnPreparation, TurnRequest,
};
pub use compact::{
    fail_next_compaction_identity, script_compaction_notify_faults, CompactionNotifyFault,
    COMPACTION_TERMINAL_UNDELIVERED, SUMMARY_BUDGET_RESERVE_TOKENS,
};

/// `shutdown_running` emits this as `TurnOutcome::Error`. It is an internal
/// stop, not a model failure the parent can reload.
pub(crate) const SHUTDOWN_TURN_ERROR: &str = "session shut down";
pub use compact_policy::CompactPolicy;
pub(crate) use events::WeakSessionEventSender;
pub use events::{
    session_event_channel, CompactionSummaryOp, CompactionTerminal, EventDeliveryPolicy,
    EventWriteToken, OutputBarrierReceipt, QueuedKind, QueuedPromptView, RouteUsageOrigin,
    SessionEvent, SessionEventReceiver, SessionEventSender, SessionOperation, SessionSendError,
    StopCause, SubagentWriteReceipt, SubagentWriteStatus, SubscribeError,
};
pub use handle::{
    ActorExitProbe, ClientPromptReceipts, SessionHandle, SubmittedOperation, SubmittedPrompt,
    SubmittedSkill,
};
pub use rewind_state::RewindState;
pub(crate) use route_bind::{
    bind_recorded_route, in_effect_endpoint, last_route, memory_from_parts, publish_in_effect,
    thinking_for_snapshot, RouteMemoryState,
};
pub use route_bind::{
    clamp_retained_thinking, route_snapshot_from_sampler, sampler_config_from_route,
};
pub(crate) use spawn::{prepare_session, spawn, start_prepared, PreparedSession};
pub use steer::{
    interjection_reminder, InjectTestPause, INTERJECTION_NOTE, SUBAGENT_FOLLOWUP_NOTE,
    UNFINISHED_TASKS_REMINDER,
};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

use chat::ChatStateHandle;
use mcp::{redact_status_error, McpRuntime, McpServerStatus};
use protocol::{ProviderScope, ThinkingLevel};
use sampler::{SamplerHandle, SamplingEvent};
use skills::{
    discover, discover_with, normalize_skill_name, DiscoveryRoots, DiscoverySource, SkillCatalog,
    SkillInfo, SkillSourceError, SkillsConfig,
};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{PermissionHandle, SessionPolicy, ToolBridge};

pub type SharedSamplerEvents =
    Arc<tokio::sync::Mutex<tokio::sync::broadcast::Receiver<SamplingEvent>>>;

/// Test gate observed at the start of a rewind, before the rewind transaction runs.
#[derive(Clone)]
pub struct RewindTestHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// Test gate after rewind closes admission and before the subagent recheck.
#[derive(Clone)]
pub struct RewindRecheckHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
}

pub(crate) type SessionStopHook = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// Test gate observed at the start of shutdown, before cleanup replies.
#[derive(Clone)]
pub struct ShutdownTestHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
    pub fail_with: Option<String>,
}

/// Test gate observed inside `MarkSubagentTaint` before the open checkpoint is marked.
#[derive(Clone)]
pub struct SubagentTaintTestHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// Blocks the child accept receipt until `release`. `reached` fires while the oneshot is empty.
#[derive(Clone)]
pub struct SubagentAcceptSendHold {
    /// Optional pause after the receipt, before the accepted turn starts.
    pub after_sent: Option<SubagentTaintTestHold>,
    pub reached: Arc<Notify>,
    pub release: Arc<Notify>,
    pub sent: Arc<Notify>,
}

/// Fires after a notice is durable and before it is visible to `wait`.
#[derive(Clone)]
pub struct NoticePublishHold {
    pub persisted: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// Fires after `announce` and before `AppendSubagentNotice` returns.
///
/// `wait` can claim while this is held. Aggregate status must already be stored.
#[derive(Clone)]
pub struct NoticeAnnounceHold {
    pub announced: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// Parent prompts that are queued and not yet leased for injection.
pub struct ParentInputWatch {
    pending: AtomicBool,
    notify: Notify,
}

impl ParentInputWatch {
    fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    pub(crate) fn set_pending(&self, pending: bool) {
        let previous = self.pending.swap(pending, Ordering::SeqCst);
        if pending && !previous {
            self.notify.notify_waiters();
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    pub(crate) fn notify(&self) -> &Notify {
        &self.notify
    }
}

#[derive(Clone, Debug)]
pub(crate) struct NoticeWake {
    #[allow(dead_code)]
    pub seq: u64,
    pub agent_id: String,
}

pub(crate) struct NoticeBoard {
    /// Held across the status write and the queue push so `lookup` cannot
    /// observe a terminal status before the notice is claimable.
    visible: Mutex<()>,
    queue: Mutex<VecDeque<NoticeWake>>,
    announced: Mutex<BTreeSet<u64>>,
    truncated: AtomicBool,
    notify: Notify,
}

impl NoticeBoard {
    const MAX_UNOBSERVED: usize = 64;

    fn new() -> Self {
        Self {
            visible: Mutex::new(()),
            queue: Mutex::new(VecDeque::new()),
            announced: Mutex::new(BTreeSet::new()),
            truncated: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    pub(crate) fn lock_visible(&self) -> std::sync::MutexGuard<'_, ()> {
        self.visible
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `prepare` runs after the notice is accepted and before it is queued.
    /// Waiters are woken only after both are visible.
    pub(crate) fn announce_after(&self, seq: u64, agent_id: &str, prepare: impl FnOnce()) {
        let _visible = self.lock_visible();
        let mut announced = self
            .announced
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !announced.insert(seq) {
            return;
        }
        prepare();
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.push_back(NoticeWake {
            seq,
            agent_id: agent_id.to_string(),
        });
        while queue.len() > Self::MAX_UNOBSERVED {
            queue.pop_front();
            self.truncated.store(true, Ordering::SeqCst);
        }
        drop(queue);
        drop(announced);
        drop(_visible);
        self.notify.notify_waiters();
    }

    pub(crate) fn claim(&self) -> (Vec<NoticeWake>, bool) {
        let _visible = self.lock_visible();
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let items: Vec<_> = queue.drain(..).collect();
        let truncated = self.truncated.swap(false, Ordering::SeqCst);
        (items, truncated)
    }

    pub(crate) fn notify(&self) -> &Notify {
        &self.notify
    }
}

/// Admission the child actor publishes before the turn worker is scheduled.
/// An immutable queue-preview snapshot. Readers share its allocation and its
/// content guard; replacing the actor's snapshot never refunds a live reader.
pub struct QueuePreviews {
    rows: Vec<String>,
    _funding: Option<protocol::ContentReservation>,
}
impl QueuePreviews {
    fn empty_shared() -> Arc<Self> {
        static EMPTY: OnceLock<Arc<QueuePreviews>> = OnceLock::new();
        EMPTY
            .get_or_init(|| {
                Arc::new(Self {
                    rows: Vec::new(),
                    _funding: None,
                })
            })
            .clone()
    }
}
impl std::ops::Deref for QueuePreviews {
    type Target = [String];
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

pub(crate) struct AdmissionMirror {
    running_key: Mutex<Option<TurnKey>>,
    queue_hold: Mutex<Option<protocol::ContentReservation>>,
    running_prompt_id: Mutex<Option<String>>,
    queued_pending: AtomicBool,
    any_queued: AtomicBool,
}

impl AdmissionMirror {
    fn new() -> Self {
        Self {
            running_key: Mutex::new(None),
            queue_hold: Mutex::new(None),
            running_prompt_id: Mutex::new(None),
            queued_pending: AtomicBool::new(false),
            any_queued: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_queue(
        &self,
        running_prompt_id: Option<String>,
        running_key: Option<TurnKey>,
        queued_pending: bool,
        any_queued: bool,
        hold: Option<protocol::ContentReservation>,
    ) {
        *self
            .running_prompt_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = running_prompt_id;
        *self
            .running_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = running_key;
        *self.queue_hold.lock().unwrap_or_else(|e| e.into_inner()) = hold;
        self.queued_pending.store(queued_pending, Ordering::SeqCst);
        self.any_queued.store(any_queued, Ordering::SeqCst);
    }

    pub(crate) fn running_key(&self) -> Option<TurnKey> {
        self.running_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn inspect_running_prompt_id<T>(
        &self,
        inspect: impl FnOnce(Option<&str>) -> T,
    ) -> T {
        let prompt = self
            .running_prompt_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        inspect(prompt.as_deref())
    }

    pub(crate) fn running_prompt_id(&self) -> Option<String> {
        self.running_prompt_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn queued_pending(&self) -> bool {
        self.queued_pending.load(Ordering::SeqCst)
    }

    pub(crate) fn any_queued(&self) -> bool {
        self.any_queued.load(Ordering::SeqCst)
    }

    pub(crate) fn note_prompt_started(
        &self,
        prompt_id: &str,
        hold: Option<protocol::ContentReservation>,
    ) {
        *self
            .running_prompt_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prompt_id.to_string());
        *self.queue_hold.lock().unwrap_or_else(|e| e.into_inner()) = hold;
    }
}

pub(crate) type ChildTurnAdmission =
    Arc<dyn Fn(&ProviderScope) -> Result<(), String> + Send + Sync>;
type PromptStartedHook = Arc<dyn Fn(&str) + Send + Sync>;
type SteerResolveTestHold = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

pub type DisabledProviderReader = dyn Fn(&mut dyn FnMut(&BTreeSet<String>)) + Send + Sync;

/// Cancellation races a short filesystem rename, not the session actor mailbox.
/// The lock defines whether cancellation or the durable start commits first;
/// cancellation itself never waits for the filesystem operation.
pub(crate) struct ImmediateTurnCancel {
    gate: Mutex<()>,
    pub(crate) token: CancellationToken,
}
impl ImmediateTurnCancel {
    fn new(parent: Option<CancellationToken>) -> Self {
        Self {
            gate: Mutex::new(()),
            token: parent.map_or_else(CancellationToken::new, |parent| parent.child_token()),
        }
    }
    fn cancel(&self) {
        match self.gate.try_lock() {
            Ok(_gate) => self.token.cancel(),
            Err(std::sync::TryLockError::Poisoned(error)) => {
                let _gate = error.into_inner();
                self.token.cancel();
            }
            Err(std::sync::TryLockError::WouldBlock) => self.token.cancel(),
        }
    }
    pub(crate) fn commit(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> chat::ChatResult<()> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if self.token.is_cancelled() {
            return Err(chat::ChatError::PreconditionRejected);
        }
        std::fs::rename(from, to).map_err(Into::into)
    }
}

/// A preparing/running turn owns this guard. Dropping its actor future cancels
/// an outstanding commit even while the chat actor still holds callback clones.
pub(crate) struct ImmediateTurnOwner(Arc<ImmediateTurnCancel>);
impl ImmediateTurnOwner {
    pub(crate) fn shared(&self) -> Arc<ImmediateTurnCancel> {
        self.0.clone()
    }
}
impl std::ops::Deref for ImmediateTurnOwner {
    type Target = ImmediateTurnCancel;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for ImmediateTurnOwner {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Shared session objects the manager observes without taking the actor mailbox.
#[derive(Clone)]
pub(crate) struct SessionHub {
    immediate_cancel: Arc<Mutex<Weak<ImmediateTurnCancel>>>,
    pub parent_input: Arc<ParentInputWatch>,
    pub notices: Arc<NoticeBoard>,
    pub notice_hold: Arc<Mutex<Option<NoticePublishHold>>>,
    pub announce_hold: Arc<Mutex<Option<NoticeAnnounceHold>>>,
    pub steer_resolve_hold: Arc<Mutex<Option<SteerResolveTestHold>>>,
    pub last_accepted: Arc<Mutex<Option<String>>>,
    pub admission: Arc<AdmissionMirror>,
    pub queue_preview: Arc<Mutex<Arc<QueuePreviews>>>,
    pub prompt_started: Arc<Mutex<Option<PromptStartedHook>>>,
    pub turn_admission: Arc<Mutex<Option<ChildTurnAdmission>>>,
    pub disabled_providers: Arc<Mutex<Arc<DisabledProviderReader>>>,
    pub before_delete: Arc<Mutex<Option<SessionStopHook>>>,
    /// Test hook. The next N parent notice appends fail before they touch the transcript.
    pub notice_failures: Arc<AtomicUsize>,
}

impl SessionHub {
    pub(crate) fn register_immediate_turn_cancel(
        &self,
        parent: Option<CancellationToken>,
    ) -> ImmediateTurnOwner {
        let owner = Arc::new(ImmediateTurnCancel::new(parent));
        *self
            .immediate_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&owner);
        ImmediateTurnOwner(owner)
    }
    pub(crate) fn cancel_immediate_turn(&self) {
        let owner = self
            .immediate_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade();
        if let Some(owner) = owner {
            owner.cancel();
        }
    }
    pub(crate) fn immediate_turn_cancelled(&self) -> bool {
        self.immediate_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .is_some_and(|owner| owner.token.is_cancelled())
    }

    pub(crate) fn new() -> Self {
        Self {
            immediate_cancel: Arc::new(Mutex::new(Weak::new())),
            parent_input: Arc::new(ParentInputWatch::new()),
            notices: Arc::new(NoticeBoard::new()),
            notice_hold: Arc::new(Mutex::new(None)),
            announce_hold: Arc::new(Mutex::new(None)),
            steer_resolve_hold: Arc::new(Mutex::new(None)),
            last_accepted: Arc::new(Mutex::new(None)),
            admission: Arc::new(AdmissionMirror::new()),
            queue_preview: Arc::new(Mutex::new(QueuePreviews::empty_shared())),
            prompt_started: Arc::new(Mutex::new(None)),
            turn_admission: Arc::new(Mutex::new(None)),
            disabled_providers: Arc::new(Mutex::new(Arc::new(|visit| visit(&BTreeSet::new())))),
            before_delete: Arc::new(Mutex::new(None)),
            notice_failures: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn set_disabled_providers(&self, providers: Arc<DisabledProviderReader>) {
        *self
            .disabled_providers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = providers;
    }

    pub(crate) fn take_injected_notice_failure(&self) -> bool {
        loop {
            let current = self.notice_failures.load(Ordering::SeqCst);
            if current == 0 {
                return false;
            }
            if self
                .notice_failures
                .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }
}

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
    /// Authorized logical workspace for this session; None is unconfirmed.
    pub workspace: Option<protocol::WorkspaceIdentity>,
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
    /// Session-level compact suppress (Turn vs Sticky). Sticky is in-memory only.
    pub compact: Arc<CompactPolicy>,
    /// Session-level MCP/Skill fixture. Disabled unless tests declare enabled servers.
    pub extensions: ExtensionOps,
    /// Session-command mailbox sender, cloned onto the turn worker for lease/resolve.
    pub cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    /// Per-session inject pause for tests. Production stays `None`.
    pub inject_pause: Arc<Mutex<Option<InjectTestPause>>>,
    /// Whether the active model route accepts image input.
    pub accepts_images: bool,
    /// Catalog the session may switch to. Does not retarget the sampler by itself.
    pub routes: Vec<RouteSnapshot>,
    pub default_thinking_level: ThinkingLevel,
    /// Config provider id of the live route. Empty until the first successful switch.
    pub route_name: String,
    pub reasoning: bool,
    /// Shared so a turn already in flight sees `/effort` on its next sample.
    pub thinking_level: Arc<Mutex<Option<ThinkingLevel>>>,
    pub thinking_map: BTreeMap<ThinkingLevel, String>,
    /// Sampler and the last route row disagree. `start_turn` must not sample.
    pub sampling_blocked: bool,
    /// Process-start route. Rewind falls back here. `None` in sessions that never installed one.
    pub startup_route: Option<RouteSnapshot>,
    /// Process-wide slot `/new` reads. Confirmed switches, resume, rewind, and `/effort` update it.
    pub live_route: Option<Arc<Mutex<RouteSnapshot>>>,
    pub rewind_test_hold: Arc<Mutex<Option<RewindTestHold>>>,
    /// Prefix of a steer injected into the running segment.
    pub steer_note: &'static str,
    /// Child sessions start the next queued prompt after a cancel. Parents do not.
    pub resume_queue_after_cancel: bool,
    /// Parent ledger. Children share the parent's `Arc`. `None` in bare test contexts.
    pub changes: Option<Arc<ChangesLedger>>,
    /// Session that is actually executing the write. Distinct from the ledger's parent id.
    pub executor_session_id: String,
    /// Prompt index for the active turn. Tool dedup pairs it with the call id.
    pub change_turn: Arc<Mutex<String>>,
}

pub struct RunningTurn {
    pub prompt_id: String,
    pub key: TurnKey,
    pub prompt_reply: Option<oneshot::Sender<TurnOutcome>>,
    pub cancel: CancellationToken,
    pub(crate) _immediate_cancel: Option<ImmediateTurnOwner>,
    pub supervisor_join: JoinHandle<()>,
    pub worker_abort: tokio::task::AbortHandle,
    pub cancel_acks: Vec<oneshot::Sender<Vec<RestoredQueueItem>>>,
    pub admission_open: bool,
    /// Set once the worker has taken the last inject. A later steer starts its own segment.
    pub injection_closed: bool,
    pub pending: Option<PendingTurnTransition>,
    pub finished_outcome: Option<TurnOutcome>,
}

impl TurnCtx {
    pub fn idle_inject_pause() -> Arc<Mutex<Option<InjectTestPause>>> {
        Arc::new(Mutex::new(None))
    }

    pub fn idle_thinking_level() -> Arc<Mutex<Option<ThinkingLevel>>> {
        Arc::new(Mutex::new(None))
    }

    pub fn idle_rewind_hold() -> Arc<Mutex<Option<RewindTestHold>>> {
        Arc::new(Mutex::new(None))
    }

    pub fn idle_change_turn() -> Arc<Mutex<String>> {
        Arc::new(Mutex::new(String::new()))
    }

    pub(crate) async fn emit_usage(&self) {
        self.emit_usage_with_route_origin(false, &mut None).await;
    }

    pub(crate) async fn emit_usage_with_route_origin(
        &self,
        route_committed: bool,
        reservation: &mut Option<events::RouteOutboxReservation>,
    ) {
        let Ok((items, ledger)) = self.chat.model_context_usage_snapshot().await else {
            return;
        };
        let context = crate::skill_extension_context(&self.extensions.skills());
        let estimate = chat::estimate_items_tokens_with_extension_context(&items, &context);
        let used = ledger.effective_input_tokens(estimate);
        // The window is the sampler the session is executing on. Sending it
        // with used lets a subscriber that missed the startup announce pair them,
        // and a changed window stays unpublished until this fresh used value.
        let context_window = self.sampler.context_window();
        let route_committed = route_committed && {
            let sampler_model = self.sampler.model();
            // A live presentation slot is optional. A successful sampler
            // route commit remains authoritative when no slot is installed.
            self.live_route.as_ref().is_none_or(|slot| {
                let live = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                live.model_id == sampler_model && live.endpoint.model == sampler_model
            })
        };
        let window = SessionEvent::ModelWindows {
            context_window,
            max_completion_tokens: self.sampler.max_completion_tokens(),
        };
        let usage = SessionEvent::Usage { used_tokens: used };
        if route_committed {
            let _ = self.events.send_route_reserved(
                window,
                Some(RouteUsageOrigin::Window),
                reservation,
            );
            let _ = self.events.send_route_reserved(
                usage,
                Some(RouteUsageOrigin::Usage { context_window }),
                reservation,
            );
        } else {
            let _ = self.events.send_route_reserved(window, None, reservation);
            let _ = self.events.send_route_reserved(usage, None, reservation);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionServerStatus {
    Disabled,
    Connecting,
    Ready,
    Failed,
    AuthRequired,
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionSnapshot {
    pub epoch: u64,
    pub generation: u64,
    pub operation_id: Option<String>,
    pub in_flight: Option<ExtensionOperationKind>,
    pub status: ExtensionServerStatus,
    pub dirty: bool,
}

struct ExtensionOpsInner {
    runtime: Option<Arc<McpRuntime>>,
    skills: Mutex<Arc<SkillCatalog>>,
    skills_config: Mutex<SkillsConfig>,
    skill_roots: Mutex<DiscoveryRoots>,
    discovery_source: Mutex<Option<Arc<dyn DiscoverySource>>>,
    has_enabled_mcp: bool,
    hang_initialize: bool,
    hang_refresh: bool,
    fail_refresh: bool,
    epoch: AtomicU64,
    generation: AtomicU64,
    dirty: AtomicBool,
    initialize_started: AtomicU64,
    refresh_started: AtomicU64,
    wait_for_extensions: AtomicU64,
    in_flight_initialize: AtomicBool,
    in_flight_refresh: AtomicBool,
    status: Mutex<ExtensionServerStatus>,
    operation_id: Mutex<Option<String>>,
    in_flight_kind: Mutex<Option<ExtensionOperationKind>>,
    progress: Notify,
    release_initialize: Notify,
    release_refresh: Notify,
    lifetime: CancellationToken,
    replace_mcp_generations: Mutex<Vec<u64>>,
    hang_skills_reload: AtomicBool,
    skills_reload_released: AtomicBool,
    skills_reload_lock: Mutex<()>,
    skills_reload_cv: Condvar,
    skills_reload_started: AtomicU64,
    skills_published: AtomicU64,
}

#[derive(Clone)]
pub struct ExtensionOps {
    inner: Arc<ExtensionOpsInner>,
}

impl ExtensionOps {
    pub fn disabled() -> Self {
        Self::new(false, false, false)
    }

    pub fn hanging_initialize() -> Self {
        Self::new(true, true, false)
    }

    pub fn enabled() -> Self {
        Self::new(true, false, false)
    }

    pub fn hanging_refresh() -> Self {
        Self::new(true, false, true)
    }

    pub fn failing_refresh() -> Self {
        Self::with_flags(true, false, false, true)
    }

    pub fn from_runtime(runtime: Arc<McpRuntime>) -> Self {
        let enabled = runtime.has_enabled_servers();
        Self::with_runtime(Some(runtime), enabled, false, false, false)
    }

    fn new(has_enabled_mcp: bool, hang_initialize: bool, hang_refresh: bool) -> Self {
        Self::with_flags(has_enabled_mcp, hang_initialize, hang_refresh, false)
    }

    fn with_flags(
        has_enabled_mcp: bool,
        hang_initialize: bool,
        hang_refresh: bool,
        fail_refresh: bool,
    ) -> Self {
        Self::with_runtime(
            None,
            has_enabled_mcp,
            hang_initialize,
            hang_refresh,
            fail_refresh,
        )
    }

    fn with_runtime(
        runtime: Option<Arc<McpRuntime>>,
        has_enabled_mcp: bool,
        hang_initialize: bool,
        hang_refresh: bool,
        fail_refresh: bool,
    ) -> Self {
        Self {
            inner: Arc::new(ExtensionOpsInner {
                runtime,
                skills: Mutex::new(Arc::new(SkillCatalog::default())),
                skills_config: Mutex::new(SkillsConfig::default()),
                skill_roots: Mutex::new(DiscoveryRoots::default()),
                discovery_source: Mutex::new(None),
                has_enabled_mcp,
                hang_initialize,
                hang_refresh,
                fail_refresh,
                epoch: AtomicU64::new(1),
                generation: AtomicU64::new(0),
                dirty: AtomicBool::new(false),
                initialize_started: AtomicU64::new(0),
                refresh_started: AtomicU64::new(0),
                wait_for_extensions: AtomicU64::new(0),
                in_flight_initialize: AtomicBool::new(false),
                in_flight_refresh: AtomicBool::new(false),
                status: Mutex::new(ExtensionServerStatus::Disabled),
                operation_id: Mutex::new(None),
                in_flight_kind: Mutex::new(None),
                progress: Notify::new(),
                release_initialize: Notify::new(),
                release_refresh: Notify::new(),
                lifetime: CancellationToken::new(),
                replace_mcp_generations: Mutex::new(Vec::new()),
                hang_skills_reload: AtomicBool::new(false),
                skills_reload_released: AtomicBool::new(false),
                skills_reload_lock: Mutex::new(()),
                skills_reload_cv: Condvar::new(),
                skills_reload_started: AtomicU64::new(0),
                skills_published: AtomicU64::new(0),
            }),
        }
    }

    pub fn hanging_skills_reload() -> Self {
        let ops = Self::disabled();
        ops.inner.hang_skills_reload.store(true, Ordering::SeqCst);
        ops
    }

    pub fn release_skills_reload(&self) {
        let _guard = self.inner.skills_reload_lock.lock().expect("skills reload");
        self.inner
            .skills_reload_released
            .store(true, Ordering::SeqCst);
        self.inner.skills_reload_cv.notify_all();
    }

    #[cfg(feature = "test-local-accepted")]
    #[doc(hidden)]
    pub fn pause_skills_reload_for_test(&self) {
        self.inner
            .skills_reload_released
            .store(false, Ordering::SeqCst);
        self.inner.hang_skills_reload.store(true, Ordering::SeqCst);
    }

    pub fn skills_reload_started(&self) -> u64 {
        self.inner.skills_reload_started.load(Ordering::SeqCst)
    }

    pub fn skills_published(&self) -> u64 {
        self.inner.skills_published.load(Ordering::SeqCst)
    }

    pub fn has_enabled_mcp_servers(&self) -> bool {
        self.inner.has_enabled_mcp
    }

    pub fn snapshot(&self) -> ExtensionSnapshot {
        ExtensionSnapshot {
            epoch: self.inner.epoch.load(Ordering::SeqCst),
            generation: self.generation(),
            operation_id: self
                .inner
                .operation_id
                .lock()
                .expect("operation_id")
                .clone(),
            in_flight: *self.inner.in_flight_kind.lock().expect("in_flight_kind"),
            status: *self.inner.status.lock().expect("status"),
            dirty: self.is_dirty(),
        }
    }

    pub fn mcp_snapshot(&self) -> Option<mcp::McpRuntimeSnapshot> {
        self.inner
            .runtime
            .as_ref()
            .map(|runtime| runtime.snapshot())
    }

    pub fn mcp_status(&self) -> Vec<mcp::McpServerInfo> {
        self.inner
            .runtime
            .as_ref()
            .map(|runtime| runtime.status_list())
            .unwrap_or_default()
    }

    pub fn mark_dirty(&self) {
        if let Some(runtime) = &self.inner.runtime {
            for (name, status) in runtime.snapshot().statuses {
                if status == McpServerStatus::Ready {
                    runtime.mark_dirty(&name);
                }
            }
            return;
        }
        self.inner.dirty.store(true, Ordering::SeqCst);
    }

    fn is_dirty(&self) -> bool {
        if let Some(runtime) = &self.inner.runtime {
            runtime.is_dirty()
        } else {
            self.inner.dirty.load(Ordering::SeqCst)
        }
    }

    pub fn initialize_started(&self) -> u64 {
        self.inner.initialize_started.load(Ordering::SeqCst)
    }

    pub fn refresh_started(&self) -> u64 {
        self.inner.refresh_started.load(Ordering::SeqCst)
    }

    pub fn wait_for_extensions_entered(&self) -> u64 {
        self.inner.wait_for_extensions.load(Ordering::SeqCst)
    }

    pub fn mcp_replace_generations(&self) -> Vec<u64> {
        self.inner
            .replace_mcp_generations
            .lock()
            .expect("replace_mcp_generations")
            .clone()
    }

    pub fn generation(&self) -> u64 {
        if let Some(runtime) = &self.inner.runtime {
            runtime.snapshot().generation
        } else {
            self.inner.generation.load(Ordering::SeqCst)
        }
    }

    pub fn epoch(&self) -> u64 {
        self.inner.epoch.load(Ordering::SeqCst)
    }

    pub(crate) fn set_epoch(&self, epoch: u64) {
        self.inner.epoch.store(epoch, Ordering::SeqCst);
    }

    pub(crate) async fn shutdown_runtime(&self) -> Result<(), String> {
        self.inner.lifetime.cancel();
        let result = match &self.inner.runtime {
            Some(runtime) => runtime.shutdown().await.map_err(|err| err.to_string()),
            None => Ok(()),
        };
        self.force_clear_in_flight();
        result
    }

    pub fn same_runtime(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn skills_config(&self) -> SkillsConfig {
        self.inner
            .skills_config
            .lock()
            .expect("skills_config")
            .clone()
    }

    pub fn discovery_roots(&self) -> DiscoveryRoots {
        self.inner.skill_roots.lock().expect("skill_roots").clone()
    }

    pub(crate) fn force_clear_in_flight(&self) {
        self.inner
            .in_flight_initialize
            .store(false, Ordering::SeqCst);
        self.inner.in_flight_refresh.store(false, Ordering::SeqCst);
        *self.inner.in_flight_kind.lock().expect("in_flight_kind") = None;
        *self.inner.operation_id.lock().expect("operation_id") = None;
        let mut status = self.inner.status.lock().expect("status");
        if *status == ExtensionServerStatus::Connecting {
            *status = ExtensionServerStatus::Stopped;
        }
        self.inner.progress.notify_waiters();
    }

    pub(crate) fn begin_operation(
        &self,
        operation_id: &str,
        kind: ExtensionOperationKind,
        connecting: bool,
        server: Option<&str>,
    ) {
        *self.inner.operation_id.lock().expect("operation_id") = Some(operation_id.to_string());
        *self.inner.in_flight_kind.lock().expect("in_flight_kind") = Some(kind);
        if kind == ExtensionOperationKind::Initialize {
            self.inner
                .in_flight_initialize
                .store(true, Ordering::SeqCst);
            self.inner.initialize_started.fetch_add(1, Ordering::SeqCst);
        }
        if connecting {
            if let Some(runtime) = &self.inner.runtime {
                runtime.mark_connecting(server);
            }
            *self.inner.status.lock().expect("status") = ExtensionServerStatus::Connecting;
        }
        self.inner.progress.notify_waiters();
    }

    pub(crate) fn has_in_flight_initialize(&self) -> bool {
        self.inner.in_flight_initialize.load(Ordering::SeqCst)
    }

    pub(crate) fn has_in_flight_refresh(&self) -> bool {
        self.inner.in_flight_refresh.load(Ordering::SeqCst)
    }

    pub(crate) fn has_in_flight_extension_op(&self) -> bool {
        self.inner
            .in_flight_kind
            .lock()
            .expect("in_flight_kind")
            .is_some()
    }

    pub(crate) fn should_wait_for_extensions(&self) -> bool {
        self.has_in_flight_initialize()
            || self.has_in_flight_refresh()
            || self.has_in_flight_extension_op()
    }

    pub(crate) fn note_wait_for_extensions(&self) {
        self.inner
            .wait_for_extensions
            .fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn start_refresh_if_dirty(&self) -> bool {
        if !self.inner.has_enabled_mcp {
            return false;
        }
        if !self.is_dirty() {
            return false;
        }
        if self.should_wait_for_extensions() {
            return false;
        }
        self.inner.in_flight_refresh.store(true, Ordering::SeqCst);
        self.inner.refresh_started.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub fn skills(&self) -> Arc<SkillCatalog> {
        self.inner.skills.lock().expect("skills").clone()
    }

    pub fn replace_skills(&self, catalog: Arc<SkillCatalog>) {
        *self.inner.skills.lock().expect("skills") = catalog;
        self.inner.skills_published.fetch_add(1, Ordering::SeqCst);
    }

    pub fn set_skill_enabled(&self, name: &str, enabled: bool) {
        {
            let mut config = self.inner.skills_config.lock().expect("skills_config");
            let key = {
                let normalized = normalize_skill_name(name);
                if normalized.is_empty() {
                    name.to_string()
                } else {
                    normalized
                }
            };
            if enabled {
                config.disabled.retain(|n| normalize_skill_name(n) != key);
            } else if !config
                .disabled
                .iter()
                .any(|n| normalize_skill_name(n) == key)
            {
                config.disabled.push(key);
            }
        }
        self.replace_skills(Arc::new(self.skills().with_skill_enabled(name, enabled)));
    }

    pub fn set_discovery_source(&self, source: Option<Arc<dyn DiscoverySource>>) {
        *self
            .inner
            .discovery_source
            .lock()
            .expect("discovery source") = source;
    }

    pub fn discovery_source(&self) -> Option<Arc<dyn DiscoverySource>> {
        self.inner
            .discovery_source
            .lock()
            .expect("discovery source")
            .clone()
    }

    pub fn configure_skills(
        &self,
        config: SkillsConfig,
        roots: DiscoveryRoots,
        catalog: Arc<SkillCatalog>,
    ) {
        *self.inner.skills_config.lock().expect("skills_config") = config;
        *self.inner.skill_roots.lock().expect("skill_roots") = roots;
        self.replace_skills(catalog);
    }

    pub fn skills_status(&self) -> Vec<SkillInfo> {
        self.skills().skills().cloned().collect()
    }

    pub fn skills_diagnostics(&self) -> Vec<skills::SkillDiagnostic> {
        self.skills().diagnostics().to_vec()
    }

    pub fn reload_skills(&self) -> Result<Arc<SkillCatalog>, String> {
        self.inner
            .skills_reload_started
            .fetch_add(1, Ordering::SeqCst);
        if self.inner.hang_skills_reload.load(Ordering::SeqCst) {
            let mut guard = self.inner.skills_reload_lock.lock().expect("skills reload");
            while !self.inner.skills_reload_released.load(Ordering::SeqCst) {
                guard = self
                    .inner
                    .skills_reload_cv
                    .wait(guard)
                    .expect("skills reload");
            }
        }
        if self.discovery_source().is_some() {
            return Err("discovery source must be awaited on the runtime".into());
        }
        let config = self
            .inner
            .skills_config
            .lock()
            .expect("skills_config")
            .clone();
        let roots = self.inner.skill_roots.lock().expect("skill_roots").clone();
        discover(&roots, &config)
            .map(Arc::new)
            .map_err(|error| error.to_string())
    }

    /// Await an explicit discovery source on the caller runtime. `cancel` stops the reload.
    pub(crate) async fn reload_discovered(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Arc<SkillCatalog>, String> {
        self.inner
            .skills_reload_started
            .fetch_add(1, Ordering::SeqCst);
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let Some(source) = self.discovery_source() else {
            return Err("discovery source missing".into());
        };
        let config = self.skills_config();
        let roots = self.discovery_roots();
        let bound = CancelDiscovery {
            inner: source,
            cancel: cancel.clone(),
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("cancelled".into()),
            result = discover_with(&bound, &roots, &config) => {
                result.map(Arc::new).map_err(|error| error.to_string())
            }
        }
    }
}

struct CancelDiscovery {
    inner: Arc<dyn DiscoverySource>,
    cancel: CancellationToken,
}

impl DiscoverySource for CancelDiscovery {
    fn read(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
        let inner = self.inner.read(path);
        let cancel = self.cancel.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(SkillSourceError::cancelled());
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SkillSourceError::cancelled()),
                result = inner => result,
            }
        })
    }

    fn list(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<skills::SkillSourceEntry>, SkillSourceError>> + Send>>
    {
        let inner = self.inner.list(path);
        let cancel = self.cancel.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(SkillSourceError::cancelled());
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SkillSourceError::cancelled()),
                result = inner => result,
            }
        })
    }
}

impl ExtensionOps {
    pub fn publish_skills(&self, bridge: &ToolBridge) {
        let catalog = self.skills();
        let enabled = self
            .inner
            .skills_config
            .lock()
            .expect("skills_config")
            .enabled;
        if enabled && catalog.expose_load_skill() {
            bridge.set_skill_loader(Some(catalog));
        } else {
            bridge.set_skill_loader(None);
        }
    }

    pub fn turn_snapshot(&self, bridge: &ToolBridge) -> crate::ExtensionTurnSnapshot {
        let tools = bridge.snapshot();
        let skills = self.skills();
        let extension_context = crate::skill_extension_context(&skills);
        crate::ExtensionTurnSnapshot {
            tools,
            skills,
            extension_context,
        }
    }

    pub fn apply_mcp_tools(&self, bridge: &ToolBridge) {
        let Some(runtime) = &self.inner.runtime else {
            return;
        };
        let snap = runtime.snapshot();
        let current = bridge.snapshot().generation;
        if snap.generation <= current {
            return;
        }
        match bridge.replace_mcp_tools(snap.generation, snap.registrations) {
            Ok(()) => {
                self.inner
                    .replace_mcp_generations
                    .lock()
                    .expect("replace_mcp_generations")
                    .push(snap.generation);
            }
            Err(tools::RegistrationError::StaleGeneration { .. }) => {}
            Err(_) => {}
        }
    }

    pub(crate) fn status_from_runtime(&self) -> Option<ExtensionServerStatus> {
        let snap = self.mcp_snapshot()?;
        if snap
            .statuses
            .values()
            .any(|status| *status == McpServerStatus::Connecting)
        {
            return Some(ExtensionServerStatus::Connecting);
        }
        if snap
            .statuses
            .values()
            .any(|status| *status == McpServerStatus::Ready)
        {
            return Some(ExtensionServerStatus::Ready);
        }
        if snap
            .statuses
            .values()
            .any(|status| *status == McpServerStatus::AuthRequired)
        {
            return Some(ExtensionServerStatus::AuthRequired);
        }
        if snap
            .statuses
            .values()
            .any(|status| *status == McpServerStatus::Failed)
        {
            return Some(ExtensionServerStatus::Failed);
        }
        if snap
            .statuses
            .values()
            .any(|status| *status == McpServerStatus::Stopped)
        {
            return Some(ExtensionServerStatus::Stopped);
        }
        Some(ExtensionServerStatus::Disabled)
    }

    pub(crate) fn commit_completion(&self, status: ExtensionServerStatus, generation: u64) {
        self.inner
            .in_flight_initialize
            .store(false, Ordering::SeqCst);
        *self.inner.in_flight_kind.lock().expect("in_flight_kind") = None;
        *self.inner.operation_id.lock().expect("operation_id") = None;
        *self.inner.status.lock().expect("status") = status;
        self.inner.generation.store(generation, Ordering::SeqCst);
        self.inner.progress.notify_waiters();
    }

    pub(crate) async fn run_initialize(&self, cancel: &CancellationToken) -> Result<(), String> {
        if let Some(runtime) = &self.inner.runtime {
            return runtime
                .initialize(cancel.clone())
                .await
                .map_err(|error| redact_status_error(&error.to_string()));
        }
        let cancelled = if self.inner.hang_initialize {
            tokio::select! {
                _ = cancel.cancelled() => true,
                _ = self.inner.lifetime.cancelled() => true,
                _ = self.inner.release_initialize.notified() => false,
            }
        } else {
            cancel.is_cancelled() || self.inner.lifetime.is_cancelled()
        };

        if cancelled {
            Err("cancelled".into())
        } else {
            Ok(())
        }
    }

    pub async fn run_refresh(
        &self,
        cancel: &CancellationToken,
        bridge: &ToolBridge,
    ) -> Result<(), String> {
        if let Some(runtime) = &self.inner.runtime {
            let result = runtime
                .refresh_dirty_with_cancel(cancel.clone())
                .await
                .map_err(|error| match error {
                    mcp::McpError::Cancelled => "cancelled".into(),
                    other => redact_status_error(&other.to_string()),
                });
            self.inner.in_flight_refresh.store(false, Ordering::SeqCst);
            if runtime.snapshot().generation > bridge.snapshot().generation {
                self.apply_mcp_tools(bridge);
            } else if result.is_err() {
                self.inner.dirty.store(true, Ordering::SeqCst);
            }
            self.inner.progress.notify_waiters();
            return result;
        }
        if self.inner.fail_refresh {
            let cancelled = cancel.is_cancelled() || self.inner.lifetime.is_cancelled();
            return self.finish_refresh(if cancelled {
                Err("cancelled".into())
            } else {
                Err("refresh failed".into())
            });
        }
        let cancelled = if self.inner.hang_refresh {
            tokio::select! {
                _ = cancel.cancelled() => true,
                _ = self.inner.lifetime.cancelled() => true,
                _ = self.inner.release_refresh.notified() => false,
            }
        } else {
            cancel.is_cancelled() || self.inner.lifetime.is_cancelled()
        };
        self.finish_refresh(if cancelled {
            Err("cancelled".into())
        } else {
            Ok(())
        })
    }

    fn finish_refresh(&self, result: Result<(), String>) -> Result<(), String> {
        self.inner.in_flight_refresh.store(false, Ordering::SeqCst);
        if result.is_ok() {
            self.inner.dirty.store(false, Ordering::SeqCst);
            self.inner.generation.fetch_add(1, Ordering::SeqCst);
        } else {
            self.inner.dirty.store(true, Ordering::SeqCst);
        }
        self.inner.progress.notify_waiters();
        result
    }

    pub async fn run_reconnect_or_reload(
        &self,
        kind: ExtensionOperationKind,
        cancel: &CancellationToken,
        server: Option<&str>,
    ) -> Result<(), String> {
        if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
            return Err("cancelled".into());
        }
        let Some(runtime) = &self.inner.runtime else {
            return Ok(());
        };
        match kind {
            ExtensionOperationKind::Reconnect | ExtensionOperationKind::Reload => {
                let names: Vec<String> = if let Some(server) = server {
                    vec![server.to_string()]
                } else {
                    runtime
                        .snapshot()
                        .statuses
                        .into_iter()
                        .filter(|(_, status)| *status != McpServerStatus::Disabled)
                        .map(|(name, _)| name)
                        .collect()
                };
                let mut errors = Vec::new();
                for name in names {
                    if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
                        return Err("cancelled".into());
                    }
                    if let Err(error) = runtime.reconnect(&name, cancel.clone()).await {
                        match error {
                            mcp::McpError::Cancelled => return Err("cancelled".into()),
                            other => errors.push(redact_status_error(&other.to_string())),
                        }
                    }
                }
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(errors.join("; "))
                }
            }
            ExtensionOperationKind::Initialize => unreachable!("initialize uses run_initialize"),
        }
    }

    pub(crate) async fn wait_until_idle(&self, cancel: &CancellationToken) -> Result<(), String> {
        loop {
            if cancel.is_cancelled() || self.inner.lifetime.is_cancelled() {
                return Err("cancelled".into());
            }
            let notified = self.inner.progress.notified();
            if !self.should_wait_for_extensions() {
                return Ok(());
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err("cancelled".into()),
                _ = self.inner.lifetime.cancelled() => return Err("cancelled".into()),
                _ = notified => {}
            }
        }
    }
}

pub(crate) use processing::PresentationCache;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_skill_enabled_removes_title_case_disabled_entry() {
        let ops = ExtensionOps::disabled();
        let mut config = SkillsConfig::default();
        config.disabled.push("Presentations".into());
        ops.configure_skills(
            config,
            DiscoveryRoots::default(),
            Arc::new(SkillCatalog::default()),
        );
        assert_eq!(
            ops.inner
                .skills_config
                .lock()
                .expect("skills_config")
                .disabled,
            ["Presentations"]
        );

        ops.set_skill_enabled("presentations", true);

        let disabled = ops
            .inner
            .skills_config
            .lock()
            .expect("skills_config")
            .disabled
            .clone();
        assert!(
            !disabled
                .iter()
                .any(|n| normalize_skill_name(n) == "presentations"),
            "{disabled:?}"
        );
        assert!(disabled.is_empty(), "{disabled:?}");
    }
}
