use std::future::Future;
use std::pin::Pin;

mod actor;
pub(crate) use actor::quarantine_warning;
mod background_finish;
mod changes;
mod client_prompt;
mod commands;
mod compact;
mod config_commit;
mod context;
#[cfg(any(test, feature = "test-support"))]
pub use config_commit::config_save_fault;
pub use config_commit::CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED;
pub use config_commit::{CommittedConfig, PermissionMode, SessionConfigChange};
mod compact_policy;
mod event_identity;
mod events;
mod processing;
pub(crate) mod prompt_cache;
pub use processing::{
    ChildCompletionAdmission, EventPresentation, EventProcessingAdmission, EventProcessingEstimate,
    EventRetainedOwner, PresentationAssociation, PresentationSource,
};
pub(crate) mod file_read_history;
mod handle;
mod mentions;
pub(crate) mod reload;
mod rewind_cmd;
pub mod rewind_state;
mod route_bind;
#[cfg(test)]
mod route_tests;
mod shell_approval;
mod spawn;
mod stationarity;
mod steer;
pub mod tasks;
pub mod tool_calls;
pub mod turn;
mod turn_stop;

pub use changes::{ChangesError, ChangesLedger};

pub async fn initialize_empty_changes_ledger(
    parent_session_id: String,
    cwd: PathBuf,
    session_path: PathBuf,
) -> Result<(), String> {
    ChangesLedger::initialize_empty_store(parent_session_id, cwd, session_path).await
}
pub use client_prompt::{ClientSubmission, ClientTurnCancel};
#[cfg(feature = "test-local-accepted")]
pub use commands::LocalAcceptedSnapshot;
pub use commands::{
    merge_pending_transition, AgentInboxDrainer, ExtensionOperationKind, FinalizedTurn,
    FollowUpRoute, ForkSnapshot, FrozenTurn, GuidanceHandoff, InboxProbe, LiveRouteConfig,
    NextAgentTurn, PendingTurnTransition, RestoredQueueItem, RewindReport, RoleOutput,
    RouteCatalogOrigins, RouteConfigSnapshot, RouteOriginBinding, RouteSnapshot, SessionCommand,
    SteerLease, SteerPayload, SteerResolveReason, TurnKey, TurnOutcome, TurnPreparation,
    TurnRequest,
};
pub(crate) use commands::{HostSubagentSkillMeta, STEER_TARGET_ENDED};
#[cfg(any(test, feature = "test-support"))]
pub use compact::{
    fail_next_compaction_identity, script_compaction_notify_faults, CompactionNotifyFault,
};
pub use compact::{
    format_runtime_compaction_reminder, COMPACTION_TERMINAL_UNDELIVERED,
    SUMMARY_BUDGET_RESERVE_TOKENS,
};
pub use tools::ShutdownCleanupReport;

/// `shutdown_running` emits this as `TurnOutcome::Error`. It is an internal
/// stop, not a model failure the parent can reload.
pub(crate) const SHUTDOWN_TURN_ERROR: &str = "session shut down";
pub use compact_policy::CompactPolicy;
pub use context::ContextState;
pub use context::{
    allocate, space, Breakdown, ContextReport, PromptRow, SourceRow, Space, CONTEXT_UNAVAILABLE,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteChange {
    Changed,
    Unchanged,
}
pub(crate) use events::{event_payload_bytes, WeakSessionEventSender};
pub use events::{
    session_event_channel, AgentEventCorrelation, CacheUsageSnapshot, CompactionSummaryOp,
    CompactionTerminal, EventDeliveryPolicy, EventWriteToken, OutputBarrierReceipt, QueuedKind,
    QueuedPromptView, RouteUsageOrigin, SessionEvent, SessionEventReceiver, SessionEventSender,
    SessionOperation, SessionSendError, StopCause, SubagentWriteReceipt, SubagentWriteStatus,
    SubscribeError,
};
pub use handle::DeleteError;
pub use handle::{
    ActorExitProbe, ClientPromptReceipts, SessionHandle, SubagentHostHandle, SubmittedOperation,
    SubmittedPrompt, SubmittedResourcesReload, SubmittedSkill, TreeCleanupCoordinator,
};
pub(crate) use handle::{EffectivePermissionRefresher, SessionRef};
pub use rewind_state::{RewindPreview, RewindState};
pub(crate) use route_bind::{
    bind_recorded_route, in_effect_endpoint, last_route, memory_from_parts, publish_in_effect,
    thinking_for_snapshot, RouteMemoryState,
};
pub use route_bind::{
    clamp_retained_thinking, route_snapshot_from_sampler, sampler_config_from_route,
};
#[cfg(test)]
pub(crate) use spawn::spawn;
pub(crate) use spawn::{prepare_session, start_prepared, PreparedSession};
#[cfg(any(test, feature = "test-support"))]
pub use steer::InjectTestPause;
pub use steer::{
    interjection_reminder, INTERJECTION_NOTE, SUBAGENT_FOLLOWUP_NOTE, UNFINISHED_TASKS_REMINDER,
};
pub use tasks::{
    DeliverySource, DeliveryState, SessionTaskCoordinator, SessionTaskRecord, TerminalDelivery,
};

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
use std::sync::Condvar;
use std::sync::{Arc, Mutex, OnceLock, Weak};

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
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct RewindTestHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// Test gate after rewind closes admission and before the subagent recheck.
#[cfg(any(test, feature = "test-support"))]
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
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct ShutdownTestHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
    pub fail_with: Option<String>,
}

/// Test gate observed inside `MarkSubagentTaint` before the open checkpoint is marked.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct SubagentTaintTestHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// Blocks the child accept receipt until `release`. `reached` fires while the oneshot is empty.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct SubagentAcceptSendHold {
    /// Optional pause after the receipt, before the accepted turn starts.
    pub after_sent: Option<SubagentTaintTestHold>,
    pub reached: Arc<Notify>,
    pub release: Arc<Notify>,
    pub sent: Arc<Notify>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct ContextSnapshotReadHold {
    pub started: Arc<Notify>,
    pub release: Arc<Notify>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Default)]
pub struct TurnTestHooks {
    pub input_closed: Arc<Mutex<Option<InputClosedHold>>>,
    pub steer_attachment_hold: Arc<Mutex<Option<ContextSnapshotReadHold>>>,
    pub inject_pause: Arc<Mutex<Option<InjectTestPause>>>,
    pub rewind_test_hold: Arc<Mutex<Option<RewindTestHold>>>,
    pub context_snapshot_read_hold: Arc<Mutex<Option<ContextSnapshotReadHold>>>,
}

pub(crate) fn route_endpoint_aligned(
    route_name: &str,
    model_id: &str,
    live: &RouteSnapshot,
    endpoint: &sampler::EndpointUpdate,
) -> bool {
    live.route_name == route_name
        && live.model_id == model_id
        && live.model_id == endpoint.model
        && live.endpoint.model == endpoint.model
        && live.endpoint.base_url == endpoint.base_url
        && live.endpoint.api_backend == endpoint.api_backend
        && live.endpoint.models_url == endpoint.models_url
        && live.endpoint.models_inherit_request_config == endpoint.models_inherit_request_config
        && live.endpoint.auth_scheme == endpoint.auth_scheme
        && live.endpoint.api_key == endpoint.api_key
        && live.endpoint.headers == endpoint.headers
        && live.endpoint.header_values == endpoint.header_values
        && live.endpoint.query_params == endpoint.query_params
        && live.endpoint.command_cwd == endpoint.command_cwd
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Default)]
pub(crate) struct ActorTestHooks {
    pub(crate) shutdown_test_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
    pub(crate) shutdown_hold_epoch: Arc<AtomicU64>,
    pub(crate) fired_hold_epoch: Option<(u64, Option<String>)>,
    pub(crate) subagent_taint_hold: Arc<Mutex<Option<SubagentTaintTestHold>>>,
    pub(crate) accept_send_hold: Arc<Mutex<Option<SubagentAcceptSendHold>>>,
    pub(crate) fail_next_route_endpoint_unconfirmed: Arc<AtomicBool>,
    pub(crate) fail_next_route_preview_stale: Arc<AtomicBool>,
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
}

impl AdmissionMirror {
    fn new() -> Self {
        Self {
            running_key: Mutex::new(None),
            queue_hold: Mutex::new(None),
        }
    }

    pub(crate) fn set_queue(
        &self,
        running_key: Option<TurnKey>,
        hold: Option<protocol::ContentReservation>,
    ) {
        *self
            .running_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = running_key;
        *self.queue_hold.lock().unwrap_or_else(|e| e.into_inner()) = hold;
    }

    pub(crate) fn running_key(&self) -> Option<TurnKey> {
        self.running_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn note_prompt_started(&self, hold: Option<protocol::ContentReservation>) {
        *self.queue_hold.lock().unwrap_or_else(|e| e.into_inner()) = hold;
    }
}

pub(crate) type ChildTurnAdmission =
    Arc<dyn Fn(&ProviderScope) -> Result<(), String> + Send + Sync>;
type PromptStartedHook = Arc<dyn Fn(&str) + Send + Sync>;
type TurnEndedHook = Arc<dyn Fn(&str, &TurnOutcome) + Send + Sync>;
#[cfg(any(test, feature = "test-support"))]
type InputClosedHold = (Arc<Notify>, Arc<Notify>);
#[cfg(any(test, feature = "test-support"))]
type SteerResolveTestHold = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

pub type DisabledProviderReader = dyn Fn(&mut dyn FnMut(&BTreeSet<String>)) + Send + Sync;

const CANCEL_POLICY_UNSET: u8 = 0;
const CANCEL_POLICY_RECORD_ABORTED: u8 = 1;
const CANCEL_POLICY_SILENT: u8 = 2;

/// Shared atomic cancellation recording policy for one turn.
///
/// Writers must store the policy before cancelling the associated token so the
/// worker reads a consistent decision with `Acquire` ordering. `Silent`
/// (shutdown/delete/budget failure) always wins over `RecordAborted`.
#[derive(Clone, Debug)]
pub(crate) struct CancelRecordPolicy(Arc<std::sync::atomic::AtomicU8>);

impl Default for CancelRecordPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelRecordPolicy {
    pub(crate) fn new() -> Self {
        Self(Arc::new(std::sync::atomic::AtomicU8::new(
            CANCEL_POLICY_UNSET,
        )))
    }

    pub(crate) fn mark_record_aborted(&self) {
        let _ = self.0.compare_exchange(
            CANCEL_POLICY_UNSET,
            CANCEL_POLICY_RECORD_ABORTED,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
    }

    pub(crate) fn mark_silent(&self) {
        self.0
            .store(CANCEL_POLICY_SILENT, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn should_record_aborted(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire) == CANCEL_POLICY_RECORD_ABORTED
    }
}

/// Cancellation races a short filesystem rename, not the session actor mailbox.
/// The lock defines whether cancellation or the durable start commits first;
/// cancellation itself never waits for the filesystem operation.
pub(crate) struct ImmediateTurnCancel {
    gate: Mutex<()>,
    pub(crate) token: CancellationToken,
    pub(crate) record_policy: CancelRecordPolicy,
}
impl ImmediateTurnCancel {
    fn new(parent: Option<ClientTurnCancel>) -> Self {
        let (token, record_policy) = match parent {
            Some(parent) => (parent.token().child_token(), parent.policy),
            None => (CancellationToken::new(), CancelRecordPolicy::new()),
        };
        Self {
            gate: Mutex::new(()),
            token,
            record_policy,
        }
    }
    fn cancel_token(&self) {
        match self.gate.try_lock() {
            Ok(_gate) => self.token.cancel(),
            Err(std::sync::TryLockError::Poisoned(error)) => {
                let _gate = error.into_inner();
                self.token.cancel();
            }
            Err(std::sync::TryLockError::WouldBlock) => self.token.cancel(),
        }
    }
    fn cancel_for_user_cancel(&self) {
        self.record_policy.mark_record_aborted();
        self.cancel_token();
    }
    fn cancel_silent(&self) {
        self.record_policy.mark_silent();
        self.cancel_token();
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
        self.0.cancel_silent();
    }
}

/// Shared session objects the manager observes without taking the actor mailbox.
#[derive(Clone)]
pub(crate) struct SessionHub {
    immediate_cancel: Arc<Mutex<Weak<ImmediateTurnCancel>>>,
    pub parent_input: Arc<ParentInputWatch>,
    #[cfg(any(test, feature = "test-support"))]
    pub steer_resolve_hold: Arc<Mutex<Option<SteerResolveTestHold>>>,
    pub last_accepted: Arc<Mutex<Option<String>>>,
    pub admission: Arc<AdmissionMirror>,
    pub queue_preview: Arc<Mutex<Arc<QueuePreviews>>>,
    pub prompt_started: Arc<Mutex<Option<PromptStartedHook>>>,
    pub turn_ended: Arc<Mutex<Option<TurnEndedHook>>>,
    pub turn_admission: Arc<Mutex<Option<ChildTurnAdmission>>>,
    pub disabled_providers: Arc<Mutex<Arc<DisabledProviderReader>>>,
    pub before_delete: Arc<Mutex<Option<SessionStopHook>>>,
    pub root_shutdown_clean: Arc<std::sync::atomic::AtomicBool>,
}

impl SessionHub {
    pub(crate) fn register_immediate_turn_cancel(
        &self,
        parent: Option<ClientTurnCancel>,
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
            owner.cancel_silent();
        }
    }
    pub(crate) fn cancel_immediate_turn_for_user_cancel(&self) {
        let owner = self
            .immediate_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade();
        if let Some(owner) = owner {
            owner.cancel_for_user_cancel();
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn immediate_turn_cancelled(&self) -> bool {
        self.immediate_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .is_some_and(|owner| owner.token.is_cancelled())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn wait_steer_resolve_hold(&self) {
        let hold = self
            .steer_resolve_hold
            .lock()
            .expect("steer resolve hold")
            .take();
        if let Some((started, release)) = hold {
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            started.notify_one();
            released.await;
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    pub(crate) async fn wait_steer_resolve_hold(&self) {}

    pub(crate) fn new() -> Self {
        Self {
            immediate_cancel: Arc::new(Mutex::new(Weak::new())),
            parent_input: Arc::new(ParentInputWatch::new()),
            #[cfg(any(test, feature = "test-support"))]
            steer_resolve_hold: Arc::new(Mutex::new(None)),
            last_accepted: Arc::new(Mutex::new(None)),
            admission: Arc::new(AdmissionMirror::new()),
            queue_preview: Arc::new(Mutex::new(QueuePreviews::empty_shared())),
            prompt_started: Arc::new(Mutex::new(None)),
            turn_ended: Arc::new(Mutex::new(None)),
            turn_admission: Arc::new(Mutex::new(None)),
            disabled_providers: Arc::new(Mutex::new(Arc::new(|visit| visit(&BTreeSet::new())))),
            before_delete: Arc::new(Mutex::new(None)),
            root_shutdown_clean: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn set_disabled_providers(&self, providers: Arc<DisabledProviderReader>) {
        *self
            .disabled_providers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = providers;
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
    /// Per-session test hooks (inject pause / rewind hold). Absent in default production builds.
    #[cfg(any(test, feature = "test-support"))]
    pub test_hooks: TurnTestHooks,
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
    /// Whether background task completion triggers synthetic wake turns.
    pub background_task_auto_wake: bool,
    /// Whether unresolved ordinary tasks veto a normal finish.
    pub finish_policy: tools::FinishPolicy,
    /// Shared background task delivery coordinator.
    pub tasks_coordinator: Arc<Mutex<SessionTaskCoordinator>>,
    /// Optional agent inbox drainer for safe-point draining & atomic turn chaining.
    pub inbox_drainer: Option<Arc<dyn AgentInboxDrainer>>,
    /// Immutable launch identity on the worker-owned turn context.
    pub turn_key: Option<TurnKey>,
    /// Active turn id (`AgentWake.turn_id` or user `prompt_id`), independent of `change_turn`.
    pub current_turn_id: Arc<Mutex<Option<String>>>,
    /// Shared live root policy for monotonic runtime policy tightening across child sessions.
    pub live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    /// Dispatch-time caller-taint origin binder for user turns and agent wakes.
    pub caller_taint: Option<Arc<crate::subagents::CallerTaintSession>>,
    /// Optional base correlation metadata for `TaskStarted`/`TaskCompleted` events.
    pub event_correlation: Option<AgentEventCorrelation>,
    /// Resolved Tandrio home directory (`~/.tandrio` or test override) for protected config writes.
    pub tandrio_home: Option<std::path::PathBuf>,
    /// Protected skill directories whose writes must not take the Layer 1 auto-approval fast path.
    pub protected_skill_roots: Vec<std::path::PathBuf>,
    /// Repository root (`git_root(&cwd)`) for local sessions; `None` for remote sessions.
    pub repo_root: Option<std::path::PathBuf>,
    /// Whether automatic session titling is enabled for this session (`true` for root, `false` for child).
    pub auto_title_enabled: bool,
    /// Shared auxiliary-model router for Layer 3 approval, auto-title, and difficulty classification.
    pub aux_model: Arc<crate::aux_model::AuxModelRouter>,
    /// Shared `/effort auto` toggle (`AtomicBool` because `TurnCtx` is cloned across turns).
    pub effort_auto: Arc<std::sync::atomic::AtomicBool>,
    /// Whether `AGENTS.md` startup & runtime discovery is enabled for this session.
    pub agents_md_enabled: bool,
    /// Explicit remote/authorized file backend for `AGENTS.md` discovery & compaction reads.
    pub discovery_files: Option<Arc<dyn tools::FileBackend>>,
    /// Shared mutable role catalog (with `AgentTreeManager` on root sessions).
    pub role_catalog: Arc<std::sync::RwLock<agent::RoleCatalog>>,
    /// Root-only system prompt rebuild specification used by `/reload` and dirty refreshes.
    pub system_prompt_spec: Option<Arc<SystemPromptRebuildSpec>>,
    /// Dirty flag set when tools modify startup-chain `AGENTS.md`.
    pub agents_md_dirty: Arc<AtomicBool>,
    /// Monotonic epoch incremented on each startup-chain `AGENTS.md` edit.
    pub agents_md_dirty_epoch: Arc<AtomicU64>,
    /// Bounded per-call snapshot of the exact wire request surface for `fork_turns = "all"` spawns.
    pub request_surfaces: Arc<Mutex<ForkSurfaceSlot>>,
    /// Frozen inherited wire request surface when this session was spawned with `fork_turns = "all"`.
    pub inherited_fork_surface: Option<Arc<crate::subagents::ForkRequestSurface>>,
    /// Optional workspace trust source checked on workspace binding and execution.
    pub workspace_trust_source: Option<Arc<dyn crate::host::WorkspaceTrustSource>>,
    /// Per-session slot storing the first non-empty denial guidance for the active turn.
    pub pending_approval_guidance: Arc<PendingApprovalGuidance>,
    /// In-memory projection anchor qualifying provider usage against the current request shape.
    pub context_state: Arc<ContextState>,
}

#[derive(Debug, Default)]
struct PendingApprovalGuidanceState {
    auto: AutoRefusals,
    actor_managed: bool,
    active_owner: Option<protocol::ExecutionOwner>,
    entry: Option<(protocol::ExecutionOwner, String)>,
}

/// Per-turn replay protection. Store digests, never arguments or model reasoning.
#[derive(Debug, Default)]
struct AutoRefusals {
    actions: std::collections::HashSet<[u8; 32]>,
    consecutive: u8,
    unavailable: u8,
}

/// Per-session approval guidance and automatic refusals for the active turn.
#[derive(Debug, Default)]
pub struct PendingApprovalGuidance {
    state: Mutex<PendingApprovalGuidanceState>,
}

fn guidance_owner_valid(owner: &protocol::ExecutionOwner) -> bool {
    !owner.session_id.is_empty()
        && owner
            .executor_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        && owner
            .turn_id
            .as_deref()
            .is_some_and(|turn_id| !turn_id.trim().is_empty())
}

impl PendingApprovalGuidance {
    /// Creates an empty per-session guidance slot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `owner` as the currently active model turn and clears any prior turn's slot.
    pub fn begin_turn(&self, owner: &protocol::ExecutionOwner) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.auto = AutoRefusals::default();
        guard.actor_managed = true;
        guard.active_owner = guidance_owner_valid(owner).then(|| owner.clone());
        guard.entry = None;
    }

    /// Closes active admission for `owner` while retaining any recorded guidance until settlement.
    pub fn close_turn(&self, owner: &protocol::ExecutionOwner) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_owner.as_ref() == Some(owner) {
            guard.active_owner = None;
        }
    }

    /// Closes active admission and discards any recorded guidance belonging to `owner`.
    pub fn clear_turn(&self, owner: &protocol::ExecutionOwner) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_owner.as_ref() == Some(owner) {
            guard.active_owner = None;
        }
        if guard
            .entry
            .as_ref()
            .is_some_and(|(stored, _)| stored == owner)
        {
            guard.entry = None;
        }
    }

    /// Returns whether an actor lifecycle manages turn activation for this slot.
    pub fn is_actor_managed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .actor_managed
    }

    /// Returns whether `owner` matches the currently active turn (or is valid when unmanaged).
    pub fn is_active_owner(&self, owner: &protocol::ExecutionOwner) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.actor_managed {
            guard.active_owner.as_ref() == Some(owner)
        } else {
            guidance_owner_valid(owner)
        }
    }

    // A verified action breaks a refusal streak. It tells us nothing about
    // classifier availability and never clears an earlier action's refusal.
    fn record_auto_fast_path(&self, owner: &protocol::ExecutionOwner) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_owner.as_ref() == Some(owner) {
            guard.auto.consecutive = 0;
        }
    }

    fn auto_fallback(
        &self,
        owner: &protocol::ExecutionOwner,
        action: &[u8; 32],
    ) -> Option<&'static str> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &guard.auto;
        if guard.active_owner.as_ref() != Some(owner) {
            Some("The active turn changed. Review this action.")
        } else if state.actions.contains(action) {
            Some("Auto already declined this action. Review this retry.")
        } else if state.actions.len() >= 20 || state.consecutive >= 3 {
            Some("Auto declined several actions. Review this action to continue.")
        } else if state.unavailable >= 2 {
            Some("Automatic review is unavailable. Review this action to continue.")
        } else {
            None
        }
    }

    /// True only when a fresh refusal should be sent back to the agent.
    fn record_auto_review(
        &self,
        owner: &protocol::ExecutionOwner,
        action: [u8; 32],
        verdict: &crate::aux_model::ApprovalVerdict,
    ) -> bool {
        use crate::aux_model::ApprovalVerdict;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_owner.as_ref() != Some(owner) {
            return false;
        }
        let state = &mut guard.auto;
        match verdict {
            ApprovalVerdict::Allow => {
                state.consecutive = 0;
                state.unavailable = 0;
            }
            ApprovalVerdict::Block {
                unavailable: true, ..
            } => {
                state.unavailable = state.unavailable.saturating_add(1);
            }
            ApprovalVerdict::Block {
                unavailable: false, ..
            } => {
                state.unavailable = 0;
                if state.actions.len() >= 20 || !state.actions.insert(action) {
                    return false;
                }
                state.consecutive = state.consecutive.saturating_add(1);
                return state.consecutive < 3 && state.actions.len() < 20;
            }
        }
        false
    }

    /// Records the first non-empty guidance string for `owner`; later or blank inputs return `false`.
    pub fn record(&self, owner: &protocol::ExecutionOwner, text: String) -> bool {
        if !guidance_owner_valid(owner) || text.trim().is_empty() {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.actor_managed && guard.active_owner.as_ref() != Some(owner) {
            return false;
        }
        if guard.entry.is_some() {
            return false;
        }
        guard.entry = Some((owner.clone(), text));
        true
    }

    /// Takes the pending guidance string if it matches `owner`.
    pub fn take(&self, owner: &protocol::ExecutionOwner) -> Option<String> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let matches = guard
            .entry
            .as_ref()
            .is_some_and(|(stored, _)| stored == owner);
        if !matches {
            return None;
        }
        guard.entry.take().map(|(_, text)| text)
    }
}

const MAX_FORK_SURFACE_ENTRIES: usize = 128;

/// Immutable per-request context captured right before sampling so `spawn_agent`
/// sees the same wire surface and role catalog snapshot that triggered the call.
#[derive(Clone, Debug)]
pub struct CapturedRequestContext {
    pub(crate) cache_policy: prompt_cache::ForkCachePolicy,
    pub(crate) spawn_models: Arc<crate::subagents::model::SpawnModels>,
    pub surface: Arc<crate::subagents::ForkRequestSurface>,
    pub role_catalog: Arc<agent::RoleCatalog>,
    pub(crate) parent_history_len: usize,
}

/// Bounded per-call cache of exact request contexts captured right before sampling.
/// Entries referenced by any in-flight tool batch (`active_batches`) are pinned until
/// the batch finishes, so large batches (> `MAX_FORK_SURFACE_ENTRIES` calls) never
/// evict sibling entries within the same batch.
#[derive(Debug, Default)]
pub struct ForkSurfaceSlot {
    // Set only by host-delivered tasks, never reconstructed from the transcript.
    pub(crate) inherited_prohibitions: crate::subagents::model::ModelProhibitions,
    next_batch_id: u64,
    active_batches: std::collections::HashSet<u64>,
    order: std::collections::VecDeque<(Option<String>, String)>,
    entries: std::collections::HashMap<(Option<String>, String), (u64, CapturedRequestContext)>,
}

/// RAII guard pinning all request-context entries recorded for an active tool batch.
pub struct ActiveSurfaceBatchGuard {
    slot: Arc<Mutex<ForkSurfaceSlot>>,
    batch_id: u64,
}

impl ActiveSurfaceBatchGuard {
    pub fn enter(slot: &Arc<Mutex<ForkSurfaceSlot>>) -> Self {
        let batch_id = slot.lock().unwrap_or_else(|p| p.into_inner()).begin_batch();
        Self {
            slot: Arc::clone(slot),
            batch_id,
        }
    }

    pub fn batch_id(&self) -> u64 {
        self.batch_id
    }
}

impl Drop for ActiveSurfaceBatchGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            slot.end_batch(self.batch_id);
        }
    }
}

impl ForkSurfaceSlot {
    pub fn begin_batch(&mut self) -> u64 {
        self.next_batch_id = self.next_batch_id.wrapping_add(1).max(1);
        self.active_batches.insert(self.next_batch_id);
        self.next_batch_id
    }

    pub fn end_batch(&mut self, batch_id: u64) {
        self.active_batches.remove(&batch_id);
        self.trim_inactive();
    }

    #[cfg(test)]
    pub fn record(
        &mut self,
        turn_id: Option<String>,
        call_id: impl Into<String>,
        context: CapturedRequestContext,
    ) {
        self.record_in_batch(0, turn_id, call_id, context);
    }

    pub fn record_in_batch(
        &mut self,
        batch_id: u64,
        turn_id: Option<String>,
        call_id: impl Into<String>,
        context: CapturedRequestContext,
    ) {
        let key = (turn_id, call_id.into());
        if self.entries.contains_key(&key) {
            self.order.retain(|existing| existing != &key);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, (batch_id, context));
        self.trim_inactive();
    }

    fn trim_inactive(&mut self) {
        if self.entries.len() <= MAX_FORK_SURFACE_ENTRIES {
            return;
        }
        let mut excess = self.entries.len() - MAX_FORK_SURFACE_ENTRIES;
        let mut retained = std::collections::VecDeque::with_capacity(self.order.len());
        while let Some(key) = self.order.pop_front() {
            if excess > 0
                && self
                    .entries
                    .get(&key)
                    .is_some_and(|(batch_id, _)| !self.active_batches.contains(batch_id))
            {
                self.entries.remove(&key);
                excess -= 1;
            } else {
                retained.push_back(key);
            }
        }
        self.order = retained;
    }

    pub fn get(&self, turn_id: Option<&str>, call_id: &str) -> Option<CapturedRequestContext> {
        let key = (turn_id.map(str::to_string), call_id.to_string());
        self.entries.get(&key).map(|(_, ctx)| ctx.clone())
    }
}

#[derive(Clone, Debug)]
pub struct SystemPromptRebuildSpec {
    pub profile: agent::PromptProfile,
    pub base_capabilities: agent::AgentCapabilities,
    pub remote_workspace: bool,
    pub workspace_git_root: Option<PathBuf>,
    pub explicit_config_roles: Vec<agent::AgentRole>,
    pub last_agents_rendered: Arc<std::sync::Mutex<Option<String>>>,
    /// When true (`fork_turns = "all"`), `/reload` refreshes roles only and keeps the inherited system prompt verbatim.
    pub freeze_inherited_prompt: bool,
}

pub struct RunningTurn {
    pub prompt_id: String,
    pub key: TurnKey,
    pub prompt_reply: Option<oneshot::Sender<TurnOutcome>>,
    pub cancel: CancellationToken,
    pub(crate) turn_cancel: CancellationToken,
    pub(crate) cancel_policy: CancelRecordPolicy,
    pub(crate) _immediate_cancel: Option<ImmediateTurnOwner>,
    pub supervisor_join: JoinHandle<()>,
    pub worker_abort: tokio::task::AbortHandle,
    pub cancel_acks: Vec<oneshot::Sender<Vec<RestoredQueueItem>>>,
    pub turn_cancel_acks: Vec<oneshot::Sender<tools::HostCancelOutcome>>,
    pub admission_open: bool,
    /// Set once the worker has taken the last inject. A later steer starts its own segment.
    pub injection_closed: bool,
    pub(crate) frozen: Option<Arc<FrozenTurn>>,
    pub(crate) task_handoffs: Vec<protocol::TransferReceipt>,
    /// A worker exiting on a commit conflict still owns only this limit's scope.
    pub(crate) limit_on_exit: Option<protocol::BackgroundReportReason>,
    pub(crate) runtime_generation: u64,
    pub(crate) vetoed_through: Option<u64>,
    pub pending: Option<PendingTurnTransition>,
    pub finished_outcome: Option<TurnOutcome>,
    pub is_synthetic_wake: bool,
    pub execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl TurnCtx {
    // The persistent change index can outlive a turn, for instance during
    // manual compaction or an idle catalog reload. Only use the active ID here.
    pub(crate) fn trace_turn_id(&self) -> Option<String> {
        self.current_turn_id.lock().ok().and_then(|id| id.clone())
    }

    pub(crate) fn cancel_active_requests(&self, include_compact: bool) {
        if let Ok(guard) = self.current_request_id.lock() {
            if let Some(request_id) = guard.as_ref() {
                self.sampler.cancel(request_id);
            }
        }
        if include_compact {
            if let Ok(guard) = self.compact.active_request_id().lock() {
                if let Some(request_id) = guard.as_ref() {
                    self.sampler.cancel(request_id);
                }
            }
        }
    }
    pub fn idle_tasks_coordinator() -> Arc<Mutex<SessionTaskCoordinator>> {
        Arc::new(Mutex::new(SessionTaskCoordinator::new()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn idle_inject_pause() -> Arc<Mutex<Option<InjectTestPause>>> {
        Arc::new(Mutex::new(None))
    }

    pub fn idle_thinking_level() -> Arc<Mutex<Option<ThinkingLevel>>> {
        Arc::new(Mutex::new(None))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn idle_rewind_hold() -> Arc<Mutex<Option<RewindTestHold>>> {
        Arc::new(Mutex::new(None))
    }

    pub fn idle_change_turn() -> Arc<Mutex<String>> {
        Arc::new(Mutex::new(String::new()))
    }

    pub fn idle_current_turn_id() -> Arc<Mutex<Option<String>>> {
        Arc::new(Mutex::new(None))
    }

    pub fn idle_aux_model() -> Arc<crate::aux_model::AuxModelRouter> {
        Arc::new(crate::aux_model::AuxModelRouter::unavailable_stub())
    }

    pub fn idle_effort_auto() -> Arc<std::sync::atomic::AtomicBool> {
        Arc::new(std::sync::atomic::AtomicBool::new(false))
    }

    pub fn idle_role_catalog() -> Arc<std::sync::RwLock<agent::RoleCatalog>> {
        Arc::new(std::sync::RwLock::new(agent::RoleCatalog::builtin()))
    }

    pub fn idle_agents_md_dirty() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    pub fn idle_agents_md_dirty_epoch() -> Arc<AtomicU64> {
        Arc::new(AtomicU64::new(0))
    }

    pub fn idle_request_surfaces() -> Arc<Mutex<ForkSurfaceSlot>> {
        Arc::new(Mutex::new(ForkSurfaceSlot::default()))
    }

    pub fn idle_pending_approval_guidance() -> Arc<PendingApprovalGuidance> {
        Arc::new(PendingApprovalGuidance::new())
    }

    /// Builds the execution-owner tuple identifying `turn_id` within this session.
    pub fn execution_owner_for_turn(&self, turn_id: &str) -> protocol::ExecutionOwner {
        protocol::ExecutionOwner {
            session_id: self.executor_session_id.clone(),
            executor_id: Some(self.executor_session_id.clone()),
            turn_id: (!turn_id.trim().is_empty()).then(|| turn_id.to_owned()),
        }
    }

    pub fn effective_policy(&self) -> SessionPolicy {
        match &self.live_root_policy {
            Some(live) => self
                .policy
                .tighten_with(&live.read().unwrap_or_else(|poisoned| poisoned.into_inner())),
            None => self.policy.clone(),
        }
    }

    /// Configured permission mode from atomic permission flags (independent of workspace trust).
    pub fn configured_permission_mode(&self) -> PermissionMode {
        PermissionMode::from_flags(
            self.permission.bypass(),
            self.permission.accept_edits(),
            self.permission.auto_approve(),
        )
    }

    /// Returns `true` when this session was wired with an explicit `WorkspaceTrustSource`.
    pub fn has_workspace_trust_source(&self) -> bool {
        self.workspace_trust_source.is_some()
    }

    /// Resolve workspace trust for the session's bound workspace identity.
    pub async fn effective_workspace_trust(&self) -> crate::host::WorkspaceTrust {
        let Some(source) = self.workspace_trust_source.as_ref() else {
            return crate::host::WorkspaceTrust::Trusted;
        };
        let trust = match self.workspace.as_ref() {
            Some(workspace) => source.resolve(workspace).await,
            None => crate::host::WorkspaceTrust::Unknown,
        };
        let configured = self.configured_permission_mode();
        self.events.publish_effective_permission_if_changed(
            &self.executor_session_id,
            self.workspace.as_ref(),
            configured,
            trust,
        );
        trust
    }

    /// Resolve trust and publish the effective permission mode event if changed.
    pub(crate) async fn publish_effective_permission_mode(
        &self,
    ) -> (PermissionMode, PermissionMode, crate::host::WorkspaceTrust) {
        let trust = self.effective_workspace_trust().await;
        let configured = self.configured_permission_mode();
        let effective = configured.effective_for_trust(trust);
        (configured, effective, trust)
    }

    pub(crate) async fn emit_usage(&self) {
        let _ = self.emit_usage_with_route_origin(false, &mut None).await;
    }

    pub(crate) async fn emit_usage_with_route_origin(
        &self,
        route_committed: bool,
        reservation: &mut Option<events::RouteOutboxReservation>,
    ) -> Result<(), ()> {
        let revision = self.context_state.revision();
        let Ok((items, ledger)) = self.chat.model_context_usage_snapshot().await else {
            return Err(());
        };
        let (tools, extension) = context::surface(self);
        let (used, cache) = context::projected_usage(
            self,
            &items,
            &ledger,
            self.provider_scope.clone(),
            self.accepts_images,
            tools,
            &extension,
            revision,
        );
        // The window is the sampler the session is executing on. Sending it
        // with used lets a subscriber that missed the startup announce pair them,
        // and a changed window stays unpublished until this fresh used value.
        let windows = self.sampler.active_windows();
        let endpoint = self.sampler.current_endpoint();
        let route_committed = route_committed && {
            // A live presentation slot is optional. A successful sampler
            // route commit remains authoritative when no slot is installed.
            self.live_route.as_ref().is_none_or(|slot| {
                let live = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                route_endpoint_aligned(
                    &self.route_name,
                    &self.provider_scope.model,
                    &live,
                    &endpoint,
                )
            })
        };
        let window = SessionEvent::ModelWindows {
            context_window: windows.context_window,
            context_window_known: windows.context_window_known,
            max_completion_tokens: windows.max_completion_tokens,
        };
        let usage = cache.event_for_display(used);
        if route_committed {
            self.events
                .send_route_reserved(window, Some(RouteUsageOrigin::Window), reservation)
                .map_err(|_| ())?;
            self.events
                .send_route_reserved(
                    usage,
                    Some(RouteUsageOrigin::Usage {
                        context_window: windows.context_window,
                    }),
                    reservation,
                )
                .map_err(|_| ())?;
        } else {
            self.events
                .send_route_reserved(window, None, reservation)
                .map_err(|_| ())?;
            self.events
                .send_route_reserved(usage, None, reservation)
                .map_err(|_| ())?;
        }
        Ok(())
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
    #[cfg(any(test, feature = "test-support"))]
    hang_initialize: bool,
    #[cfg(any(test, feature = "test-support"))]
    hang_refresh: bool,
    #[cfg(any(test, feature = "test-support"))]
    fail_refresh: bool,
    epoch: AtomicU64,
    generation: AtomicU64,
    dirty: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    initialize_started: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    refresh_started: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    wait_for_extensions: AtomicU64,
    in_flight_initialize: AtomicBool,
    in_flight_refresh: AtomicBool,
    status: Mutex<ExtensionServerStatus>,
    operation_id: Mutex<Option<String>>,
    in_flight_kind: Mutex<Option<ExtensionOperationKind>>,
    progress: Notify,
    #[cfg(any(test, feature = "test-support"))]
    release_initialize: Notify,
    #[cfg(any(test, feature = "test-support"))]
    release_refresh: Notify,
    lifetime: CancellationToken,
    #[cfg(any(test, feature = "test-support"))]
    replace_mcp_generations: Mutex<Vec<u64>>,
    #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
    hang_skills_reload: AtomicBool,
    #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
    skills_reload_released: AtomicBool,
    #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
    skills_reload_lock: Mutex<()>,
    #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
    skills_reload_cv: Condvar,
    #[cfg(any(test, feature = "test-support"))]
    skills_reload_started: AtomicU64,
    skills_published: AtomicU64,
    skills_dirty: AtomicBool,
    skills_dirty_state: Mutex<(bool, u64)>,
}

#[derive(Clone)]
pub struct ExtensionOps {
    inner: Arc<ExtensionOpsInner>,
}

impl ExtensionOps {
    pub fn disabled() -> Self {
        Self::with_runtime(None, false)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn hanging_initialize() -> Self {
        Self::new(true, true, false)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn enabled() -> Self {
        Self::new(true, false, false)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn hanging_refresh() -> Self {
        Self::new(true, false, true)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn failing_refresh() -> Self {
        Self::with_flags(true, false, false, true)
    }

    pub fn from_runtime(runtime: Arc<McpRuntime>) -> Self {
        let enabled = runtime.has_enabled_servers();
        Self::with_runtime(Some(runtime), enabled)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn new(has_enabled_mcp: bool, hang_initialize: bool, hang_refresh: bool) -> Self {
        Self::with_flags(has_enabled_mcp, hang_initialize, hang_refresh, false)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn with_flags(
        has_enabled_mcp: bool,
        hang_initialize: bool,
        hang_refresh: bool,
        fail_refresh: bool,
    ) -> Self {
        let mut ops = Self::with_runtime(None, has_enabled_mcp);
        let inner = Arc::get_mut(&mut ops.inner).expect("fresh ExtensionOps");
        inner.hang_initialize = hang_initialize;
        inner.hang_refresh = hang_refresh;
        inner.fail_refresh = fail_refresh;
        ops
    }

    fn with_runtime(runtime: Option<Arc<McpRuntime>>, has_enabled_mcp: bool) -> Self {
        Self {
            inner: Arc::new(ExtensionOpsInner {
                runtime,
                skills: Mutex::new(Arc::new(SkillCatalog::default())),
                skills_config: Mutex::new(SkillsConfig::default()),
                skill_roots: Mutex::new(DiscoveryRoots::default()),
                discovery_source: Mutex::new(None),
                has_enabled_mcp,
                #[cfg(any(test, feature = "test-support"))]
                hang_initialize: false,
                #[cfg(any(test, feature = "test-support"))]
                hang_refresh: false,
                #[cfg(any(test, feature = "test-support"))]
                fail_refresh: false,
                epoch: AtomicU64::new(1),
                generation: AtomicU64::new(0),
                dirty: AtomicBool::new(false),
                #[cfg(any(test, feature = "test-support"))]
                initialize_started: AtomicU64::new(0),
                #[cfg(any(test, feature = "test-support"))]
                refresh_started: AtomicU64::new(0),
                #[cfg(any(test, feature = "test-support"))]
                wait_for_extensions: AtomicU64::new(0),
                in_flight_initialize: AtomicBool::new(false),
                in_flight_refresh: AtomicBool::new(false),
                status: Mutex::new(ExtensionServerStatus::Disabled),
                operation_id: Mutex::new(None),
                in_flight_kind: Mutex::new(None),
                progress: Notify::new(),
                #[cfg(any(test, feature = "test-support"))]
                release_initialize: Notify::new(),
                #[cfg(any(test, feature = "test-support"))]
                release_refresh: Notify::new(),
                lifetime: CancellationToken::new(),
                #[cfg(any(test, feature = "test-support"))]
                replace_mcp_generations: Mutex::new(Vec::new()),
                #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
                hang_skills_reload: AtomicBool::new(false),
                #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
                skills_reload_released: AtomicBool::new(false),
                #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
                skills_reload_lock: Mutex::new(()),
                #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
                skills_reload_cv: Condvar::new(),
                #[cfg(any(test, feature = "test-support"))]
                skills_reload_started: AtomicU64::new(0),
                skills_published: AtomicU64::new(0),
                skills_dirty: AtomicBool::new(false),
                skills_dirty_state: Mutex::new((false, 0)),
            }),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn hanging_skills_reload() -> Self {
        let ops = Self::disabled();
        ops.inner.hang_skills_reload.store(true, Ordering::SeqCst);
        ops
    }

    #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
    pub fn release_skills_reload(&self) {
        let _guard = self.inner.skills_reload_lock.lock().expect("skills reload");
        self.inner
            .skills_reload_released
            .store(true, Ordering::SeqCst);
        self.inner.skills_reload_cv.notify_all();
    }

    #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
    #[doc(hidden)]
    pub fn pause_skills_reload_for_test(&self) {
        self.inner
            .skills_reload_released
            .store(false, Ordering::SeqCst);
        self.inner.hang_skills_reload.store(true, Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn skills_reload_started(&self) -> u64 {
        self.inner.skills_reload_started.load(Ordering::SeqCst)
    }

    /// Publication generation, independent of dirty flags and scan attempts.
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn initialize_started(&self) -> u64 {
        self.inner.initialize_started.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn refresh_started(&self) -> u64 {
        self.inner.refresh_started.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn wait_for_extensions_entered(&self) -> u64 {
        self.inner.wait_for_extensions.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-support"))]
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

    pub(crate) fn lifetime_token(&self) -> CancellationToken {
        self.inner.lifetime.clone()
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
            self.note_initialize_started();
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

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn note_wait_for_extensions(&self) {
        self.inner
            .wait_for_extensions
            .fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    pub(crate) fn note_wait_for_extensions(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    fn note_initialize_started(&self) {
        self.inner.initialize_started.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn note_initialize_started(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    fn note_refresh_started(&self) {
        self.inner.refresh_started.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn note_refresh_started(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    fn note_skills_reload_started(&self) {
        self.inner
            .skills_reload_started
            .fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn note_skills_reload_started(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    fn record_mcp_replace_generation(&self, generation: u64) {
        self.inner
            .replace_mcp_generations
            .lock()
            .expect("replace_mcp_generations")
            .push(generation);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    fn record_mcp_replace_generation(&self, _generation: u64) {}

    #[cfg(any(test, feature = "test-support", feature = "test-local-accepted"))]
    fn wait_skills_reload_gate(&self) {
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
    }

    #[cfg(not(any(test, feature = "test-support", feature = "test-local-accepted")))]
    #[inline(always)]
    fn wait_skills_reload_gate(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    async fn await_test_initialize_hang(&self, cancel: &CancellationToken) -> Option<bool> {
        if !self.inner.hang_initialize {
            return None;
        }
        Some(tokio::select! {
            _ = cancel.cancelled() => true,
            _ = self.inner.lifetime.cancelled() => true,
            _ = self.inner.release_initialize.notified() => false,
        })
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn await_test_initialize_hang(&self, _cancel: &CancellationToken) -> Option<bool> {
        None
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn run_test_refresh_stub(
        &self,
        cancel: &CancellationToken,
    ) -> Option<Result<(), String>> {
        if self.inner.fail_refresh {
            let cancelled = cancel.is_cancelled() || self.inner.lifetime.is_cancelled();
            return Some(self.finish_refresh(if cancelled {
                Err("cancelled".into())
            } else {
                Err("refresh failed".into())
            }));
        }
        if self.inner.hang_refresh {
            let cancelled = tokio::select! {
                _ = cancel.cancelled() => true,
                _ = self.inner.lifetime.cancelled() => true,
                _ = self.inner.release_refresh.notified() => false,
            };
            return Some(self.finish_refresh(if cancelled {
                Err("cancelled".into())
            } else {
                Ok(())
            }));
        }
        None
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn run_test_refresh_stub(
        &self,
        _cancel: &CancellationToken,
    ) -> Option<Result<(), String>> {
        None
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
        self.note_refresh_started();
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

    pub fn set_discovery_git_root(&self, git_root: Option<PathBuf>) {
        self.inner.skill_roots.lock().expect("skill_roots").git_root = git_root;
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
        self.note_skills_reload_started();
        self.wait_skills_reload_gate();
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
        validate_strict_skill_catalog(discover(&roots, &config).map_err(|error| error.to_string())?)
    }

    /// Await an explicit discovery source on the caller runtime. `cancel` stops the reload.
    pub(crate) async fn reload_discovered(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Arc<SkillCatalog>, String> {
        self.note_skills_reload_started();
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
                validate_strict_skill_catalog(result.map_err(|error| error.to_string())?)
            }
        }
    }

    pub fn skills_dirty(&self) -> bool {
        self.inner.skills_dirty.load(Ordering::SeqCst)
    }

    pub fn skills_dirty_epoch(&self) -> u64 {
        self.inner
            .skills_dirty_state
            .lock()
            .expect("skills_dirty_state")
            .1
    }

    pub fn mark_skills_dirty(&self) -> u64 {
        let mut guard = self
            .inner
            .skills_dirty_state
            .lock()
            .expect("skills_dirty_state");
        guard.0 = true;
        guard.1 = guard.1.wrapping_add(1);
        self.inner.skills_dirty.store(true, Ordering::SeqCst);
        guard.1
    }

    pub fn clear_skills_dirty_if_epoch(&self, expected: u64) -> bool {
        let mut guard = self
            .inner
            .skills_dirty_state
            .lock()
            .expect("skills_dirty_state");
        if guard.1 != expected {
            return false;
        }
        guard.0 = false;
        guard.1 = guard.1.wrapping_add(1);
        self.inner.skills_dirty.store(false, Ordering::SeqCst);
        true
    }

    pub(crate) fn apply_disabled_config(&self, catalog: &SkillCatalog) -> Arc<SkillCatalog> {
        let config = self.skills_config();
        Arc::new(catalog.apply_disabled_set(&config.disabled))
    }

    /// Lock-free strict scan for dirty-flag turn-boundary and frontend preflight refreshes.
    /// Does NOT touch `hang_skills_reload` lock or mutate live `ExtensionOps.skills`.
    pub async fn scan_skills_strict(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(u64, Arc<SkillCatalog>), String> {
        self.scan_skills_strict_with_git_root(None, cancel).await
    }

    pub async fn scan_skills_strict_with_git_root(
        &self,
        git_root_override: Option<Option<PathBuf>>,
        cancel: &CancellationToken,
    ) -> Result<(u64, Arc<SkillCatalog>), String> {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let scanned_epoch = self.skills_dirty_epoch();
        let config = self.skills_config();
        let mut roots = self.discovery_roots();
        if let Some(git_root) = git_root_override {
            roots.git_root = git_root;
        }
        let catalog = if let Some(source) = self.discovery_source() {
            let bound = CancelDiscovery {
                inner: source,
                cancel: cancel.clone(),
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("cancelled".into()),
                result = discover_with(&bound, &roots, &config) => {
                    result.map_err(|error| error.to_string())?
                }
            }
        } else {
            let join = tokio::task::spawn_blocking(move || discover(&roots, &config));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("cancelled".into()),
                res = join => {
                    res.map_err(|err| format!("skills scan task failed: {err}"))?
                        .map_err(|err| err.to_string())?
                }
            }
        };
        let validated = validate_strict_skill_catalog(catalog)?;
        Ok((scanned_epoch, self.apply_disabled_config(&validated)))
    }

    pub(crate) async fn refresh_dirty_for_bridge(
        &self,
        bridge: Option<&ToolBridge>,
        cancel: &CancellationToken,
    ) -> Result<Arc<SkillCatalog>, String> {
        if !self.skills_dirty() {
            return Ok(self.skills());
        }
        let (scanned_epoch, catalog) = self.scan_skills_strict(cancel).await?;
        let applied = self.apply_disabled_config(&catalog);
        self.replace_skills(applied.clone());
        if let Some(bridge) = bridge {
            self.publish_skills(bridge);
        }
        tracing::info!(target: "tandrio::catalog", kind = "skills_catalog_refreshed",
            trigger = "dirty_bridge", generation = self.skills_published(),
            session_id = bridge.and_then(|b| b.tasks.owner_session_id()).as_deref(),
            count = applied.len(), enabled_count = applied.skills().filter(|s| s.enabled).count(),
            diagnostic_count = applied.diagnostics().len());
        let _ = self.clear_skills_dirty_if_epoch(scanned_epoch);
        Ok(applied)
    }
}

fn validate_strict_skill_catalog(catalog: SkillCatalog) -> Result<Arc<SkillCatalog>, String> {
    if let Some(diag) = catalog
        .diagnostics()
        .iter()
        .find(|d| d.kind == skills::SkillDiagnosticKind::Io)
    {
        return Err(format!(
            "incomplete skill scan ({}): {}",
            diag.path.display(),
            diag.message
        ));
    }
    Ok(Arc::new(catalog))
}

pub(crate) struct CancelDiscovery {
    pub(crate) inner: Arc<dyn DiscoverySource>,
    pub(crate) cancel: CancellationToken,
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
        if enabled && catalog.expose_load_skill() && bridge.tool_scope().allows("load_skill") {
            bridge.set_skill_loader(Some(catalog));
        } else {
            bridge.set_skill_loader(None);
        }
    }

    pub fn extension_context(&self, bridge: &ToolBridge) -> String {
        crate::build_turn_extension_context(
            &self.skills(),
            bridge.tool_scope().allows("load_skill"),
            &bridge.snapshot(),
        )
    }

    pub fn turn_snapshot(&self, bridge: &ToolBridge) -> crate::ExtensionTurnSnapshot {
        let tools = bridge.snapshot();
        let skills = self.skills();
        let (extension_context, spans) = crate::extensions::build_turn_extension_context_with_spans(
            &skills,
            bridge.tool_scope().allows("load_skill"),
            &tools,
        );
        crate::ExtensionTurnSnapshot {
            tools,
            skills,
            extension_context,
            spans,
        }
    }

    pub fn apply_mcp_tools(&self, bridge: &ToolBridge) {
        self.apply_mcp_tools_for(bridge, bridge.tasks.owner_session_id().as_deref(), "dirty");
    }

    fn apply_mcp_tools_for(
        &self,
        bridge: &ToolBridge,
        session_id: Option<&str>,
        trigger: &'static str,
    ) {
        let Some(runtime) = &self.inner.runtime else {
            return;
        };
        self.publish_mcp_snapshot(bridge, runtime.snapshot(), session_id, trigger);
    }

    fn publish_mcp_snapshot(
        &self,
        bridge: &ToolBridge,
        snap: mcp::McpRuntimeSnapshot,
        session_id: Option<&str>,
        trigger: &'static str,
    ) {
        let current = bridge.snapshot().generation;
        if snap.generation <= current {
            return;
        }
        let tool_count = snap.registrations.len();
        match bridge.replace_mcp_tools(snap.generation, snap.registrations) {
            Ok(()) => {
                self.record_mcp_replace_generation(snap.generation);
                tracing::info!(target: "tandrio::catalog", kind = "mcp_catalog_refreshed",
                    session_id, trigger, previous_generation = current, generation = snap.generation,
                    server_count = snap.statuses.len(), tool_count);
            }
            Err(tools::RegistrationError::StaleGeneration { .. }) => {}
            Err(_) => tracing::warn!(target: "tandrio::catalog", kind = "mcp_catalog_rejected",
                session_id, trigger, previous_generation = current, generation = snap.generation,
                server_count = snap.statuses.len(), tool_count),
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
        let cancelled = match self.await_test_initialize_hang(cancel).await {
            Some(cancelled) => cancelled,
            None => cancel.is_cancelled() || self.inner.lifetime.is_cancelled(),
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
            if result.is_err() && !cancel.is_cancelled() {
                tracing::warn!(target: "tandrio::catalog", kind = "mcp_refresh_failed",
                    session_id = bridge.tasks.owner_session_id().as_deref(), trigger = "dirty");
            }
            return result;
        }
        if let Some(result) = self.run_test_refresh_stub(cancel).await {
            return result;
        }
        let cancelled = cancel.is_cancelled() || self.inner.lifetime.is_cancelled();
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

pub(crate) use processing::{PresentationCache, COMPLETION_NOTICE_BYTES};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_refusals_are_bounded_and_turn_scoped() {
        use crate::aux_model::{ApprovalStage, ApprovalVerdict};
        let owner = protocol::ExecutionOwner {
            session_id: "session".into(),
            executor_id: Some("session".into()),
            turn_id: Some("turn".into()),
        };
        let state = PendingApprovalGuidance::new();
        let block = |unavailable| ApprovalVerdict::Block {
            reason: "review".into(),
            unavailable,
            stage: ApprovalStage::First,
        };
        state.begin_turn(&owner);
        assert!(state.record_auto_review(&owner, [9; 32], &block(false)));
        state.record_auto_fast_path(&owner);
        assert!(state.auto_fallback(&owner, &[9; 32]).is_some());
        for i in 1..=3 {
            assert_eq!(
                state.record_auto_review(&owner, [i; 32], &block(false)),
                i < 3
            );
        }
        assert!(state.auto_fallback(&owner, &[4; 32]).is_some());
        state.begin_turn(&owner);
        assert!(state.auto_fallback(&owner, &[1; 32]).is_none());
        for i in 1..=2 {
            assert!(!state.record_auto_review(&owner, [i; 32], &block(true)));
            state.record_auto_fast_path(&owner);
            assert_eq!(state.auto_fallback(&owner, &[4; 32]).is_some(), i == 2);
        }
        state.begin_turn(&owner);
        for i in 1..=20 {
            assert_eq!(
                state.record_auto_review(&owner, [i; 32], &block(false)),
                i < 20
            );
            state.record_auto_review(&owner, [0; 32], &ApprovalVerdict::Allow);
        }
        assert!(state.auto_fallback(&owner, &[21; 32]).is_some());
        state.close_turn(&owner);
        assert!(!state.record_auto_review(&owner, [22; 32], &block(false)));
    }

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
