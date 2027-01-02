use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chat::rewind::{CheckpointTaint, Conflict};
use protocol::{ConversationItem, ImageRef, ImageSpan, SkillInvocationDisplay, ThinkingLevel};
use sampler::EndpointUpdate;
use tokio::sync::oneshot;

use super::mentions::{skill_arguments, MentionInput};
use super::ExtensionServerStatus;
use crate::subagents::{ChildSessionConfig, ProviderOrigin, SubagentOrigins};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSubagentSkillMeta {
    pub name: String,
    pub expanded_text: String,
    pub display: SkillInvocationDisplay,
}

#[derive(Clone, Debug)]
pub struct NextAgentTurn {
    pub turn_id: String,
    pub origin_message_id: Option<String>,
    pub execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// Result of coordinating a `PermissionDenied` turn with pending approval guidance
/// against an [`AgentInboxDrainer`].
pub enum GuidanceHandoff {
    /// Session has no managed child turn handoff (root session or bare test drainer);
    /// settle normally with `allow_chain = false` and dispatch guidance locally.
    NotNeeded,
    /// Managed child turn was atomically handed off to the returned admitted turn;
    /// skip `on_turn_finished_and_claim_next` for the settled turn and run guidance
    /// under the returned `turn_id` and `execution_permit`.
    Handoff(NextAgentTurn),
    /// Managed child session is stopping, closed, shutting down, or unready;
    /// settle the denied turn normally and drop guidance.
    Blocked,
}

/// Read-only view of one runtime's input admission state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxProbe {
    /// Read while the admission lock is held, including at final commit.
    pub receiver: Option<tools::OwnerKey>,
    /// The receiver's active delegation at this cut. Idle and unrelated
    /// turns leave this empty, even when a previous probe matched.
    pub takeover_turn: Option<(String, u64)>,
    pub generation: u64,
    pub version: u64,
    pub steer: bool,
    pub owner: String,
}

/// Immutable decision made while input and task admission were serialized.
#[derive(Debug)]
pub struct FrozenTurn {
    pub key: TurnKey,
    pub candidate: TurnOutcome,
    pub report: Option<Arc<protocol::BackgroundTaskReport>>,
    pub vetoed_through: Option<u64>,
    pub original_stop: Option<protocol::BackgroundReportReason>,
}

/// The only outcome eligible for publication after worker and checkpoint settlement.
#[derive(Debug)]
pub struct FinalizedTurn {
    pub frozen: Arc<FrozenTurn>,
    pub outcome: TurnOutcome,
    pub role_output: Option<RoleOutput>,
}

/// Validated role output retained independently of clipped event previews.
#[derive(Debug, Clone)]
pub struct RoleOutput {
    pub preview: String,
    pub truncated: bool,
    pub full: Option<String>,
}

#[async_trait]
pub trait AgentInboxDrainer: Send + Sync {
    /// The generation is bound to this drainer, never read from a successor.
    fn runtime_generation(&self) -> u64 {
        0
    }
    /// Claim a session-tree slot before starting an idle background wake.
    /// Only WouldBlock permits a retry. Unmanaged sessions need no permit.
    fn claim_background_wake(
        &self,
        _turn_id: &str,
    ) -> Result<Option<Arc<dyn std::any::Any + Send + Sync>>, std::io::ErrorKind> {
        Ok(None)
    }
    /// A cancelled turn still needs its owner path after admission closes.
    fn background_owner_path(&self) -> Option<String> {
        None
    }
    /// Route only the count to the root. Never forward unverified task data.
    fn forward_quarantine_warning(&self, _count: usize) -> bool {
        false
    }
    /// Invoke a short synchronous operation under the inbox admission lock.
    /// False indicates a stale or interrupted runtime.
    fn with_turn_input(&self, _turn_id: &str, visit: &mut dyn FnMut(InboxProbe)) -> bool {
        visit(InboxProbe {
            owner: "/root".into(),
            ..Default::default()
        });
        true
    }
    /// Serialize an exiting worker with admission even when the turn was
    /// interrupted. Never visit a different runtime or a successor turn.
    fn with_turn_exit(&self, id: &str, visit: &mut dyn FnMut(InboxProbe)) -> bool {
        self.with_turn_input(id, visit)
    }
    /// Validate once, before any event, local reply or terminal routing.
    fn finalize_background_turn(
        &self,
        frozen: Arc<FrozenTurn>,
        outcome: TurnOutcome,
    ) -> Arc<FinalizedTurn> {
        Arc::new(FinalizedTurn {
            frozen,
            outcome,
            role_output: None,
        })
    }
    async fn drain_ready(
        &self,
        for_running_turn: bool,
        close_if_empty: bool,
        turn_id: &str,
    ) -> Result<usize, String>;
    /// Acknowledge a managed child start under the same lock as an interrupt.
    fn accept_agent_turn(
        &self,
        turn_id: &str,
        accept: oneshot::Sender<Result<String, String>>,
    ) -> bool {
        accept.send(Ok(turn_id.to_owned())).is_ok()
    }
    /// The tree can own a claimed follow-up before the actor receives the wake.
    fn has_claimed_wake(&self, _turn_id: &str) -> bool {
        false
    }
    /// Retire a child turn's pending follow-ups at host cancellation admission.
    /// Return the number retired, or None for a stale runtime or turn.
    async fn interrupt_followups(&self, _turn_id: &str) -> Option<usize> {
        Some(0)
    }
    /// An interrupted wake must not sample a passive note or a later follow-up.
    fn interrupt_requested(&self, _turn_id: &str) -> bool {
        false
    }
    async fn retry_reports(&self) {}
    fn on_sampling_submitted(&self, message_ids: &[String]);
    /// Discard report fallbacks through this work sample, retaining transcript events.
    fn invalidate_background_report(&self, _turn_id: &str, _through: u64) {}
    /// Opens a fresh capture for a main sample of the active root turn.
    fn start_root_sample(&self, _turn_id: &str) -> Option<Arc<Mutex<super::turn::RootSampleText>>> {
        None
    }
    /// Reconciles the stream with the last nonempty assistant item after a durable commit.
    fn on_assistant_sample_committed(&self, _turn_id: &str, _message: Option<(String, bool)>) {}
    fn on_messages_compacted(&self, _message_ids: &[String]) {}
    fn wake_prompt_text(&self, _origin_message_id: Option<&str>) -> Option<String> {
        None
    }
    fn on_turn_finished_and_claim_next(
        &self,
        finished_turn_id: &str,
        outcome: &TurnOutcome,
        allow_chain: bool,
        drop_followups: bool,
    ) -> Option<NextAgentTurn>;
    /// Atomically hands off a `PermissionDenied` child turn carrying approval guidance (`c`)
    /// to a continuation turn inside the same child session without reporting an early
    /// failure to the parent session.
    fn on_turn_denied_with_guidance(&self, _finished_turn_id: &str) -> GuidanceHandoff {
        GuidanceHandoff::NotNeeded
    }
}

#[derive(Clone, Debug)]
pub struct ForkSnapshot {
    pub cache_lineage: chat::CacheLineage,
    pub(crate) native_cache_policy: bool,
    pub(crate) file_reads: super::file_read_history::ForkReadHistory,
    pub items: Vec<ConversationItem>,
    pub is_mid_turn: bool,
    pub session_path: PathBuf,
    pub child_config: ChildSessionConfig,
    pub origins: SubagentOrigins,
    pub(crate) request_surfaces: Option<Arc<std::sync::Mutex<super::ForkSurfaceSlot>>>,
}

pub(crate) fn image_refs_in_span_order(spans: &[ImageSpan]) -> Vec<ImageRef> {
    let mut images = Vec::with_capacity(spans.len());
    for span in spans {
        images.push(span.image.clone());
    }
    images
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionOperationKind {
    Initialize,
    Reconnect,
    Reload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnPreparation {
    WaitForExtensions,
    RefreshCatalog,
    LoadUserSkill,
}

pub enum TurnRequest {
    Prompt {
        text: String,
        image_spans: Vec<ImageSpan>,
        mention_source: MentionSource,
    },
    Skill {
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<ImageSpan>,
        scan_mentions: bool,
    },
    BackgroundWake,
    AgentWake {
        turn_id: String,
        origin_message_id: Option<String>,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    },
}

/// The user-authored text available for attachment scanning at dispatch.
pub enum MentionSource {
    Disabled,
    Prompt,
    LegacyClient { authored: Option<String> },
    Skill { argument_start: usize },
}

impl TurnRequest {
    pub(super) fn scans_prompt_mentions(&self) -> bool {
        matches!(
            self,
            Self::Prompt {
                mention_source: MentionSource::Prompt,
                ..
            }
        )
    }

    fn mention_parts(&self) -> Option<(&str, usize, &[ImageSpan], bool)> {
        let (text, args, spans, legacy) = match self {
            Self::Prompt {
                text,
                image_spans,
                mention_source: MentionSource::Prompt,
            } => (text, text.as_str(), image_spans.as_slice(), false),
            Self::Prompt {
                mention_source:
                    MentionSource::LegacyClient {
                        authored: Some(authored),
                    },
                ..
            } => (authored, authored.as_str(), &[][..], true),
            Self::Prompt {
                text,
                image_spans,
                mention_source: MentionSource::LegacyClient { authored: None },
            } => (text, text.as_str(), image_spans.as_slice(), true),
            Self::Prompt {
                text,
                image_spans,
                mention_source: MentionSource::Skill { argument_start },
            } => (
                text,
                text.get(*argument_start..)?,
                image_spans.as_slice(),
                false,
            ),
            Self::Skill {
                name,
                original_input,
                image_spans,
                scan_mentions: true,
                ..
            } => (
                original_input,
                skill_arguments(name, original_input),
                image_spans.as_slice(),
                false,
            ),
            _ => return None,
        };
        args.contains('@')
            .then_some((args, text.len() - args.len(), spans, legacy))
    }

    pub(super) fn mention_input(&self) -> Option<MentionInput> {
        let (text, offset, spans, legacy) = self.mention_parts()?;
        let mut input = MentionInput::from_fragment(text, offset, spans);
        input.legacy = legacy;
        Some(input)
    }

    pub(super) fn mention_input_bytes(&self) -> usize {
        self.mention_parts().map_or(0, |(text, offset, spans, _)| {
            text.len()
                + spans.iter().filter(|span| span.end >= offset).count()
                    * std::mem::size_of::<std::ops::Range<usize>>()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnKey {
    pub prompt_id: String,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FollowUpRoute {
    Queue,
    /// Insert the sidecar, flush that echo, then start sampling.
    DeferredQueue,
    SteerCurrent {
        expected_target: TurnKey,
    },
    /// Fail unless this exact turn is still accepting an injection. Never becomes the next turn.
    StrictSteer {
        expected_target: TurnKey,
    },
    ClientSteer {
        expected_target: TurnKey,
    },
}

impl FollowUpRoute {
    pub(super) fn strict_target(&self) -> Option<&TurnKey> {
        match self {
            Self::StrictSteer { expected_target } | Self::ClientSteer { expected_target } => {
                Some(expected_target)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteerPayload {
    pub prompt_id: String,
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
    pub skill: Option<HostSubagentSkillMeta>,
    pub(crate) scan_prompt_mentions: bool,
    pub(crate) mention_input: Option<MentionInput>,
}

pub struct SteerLease {
    pub lease_id: u64,
    pub target: TurnKey,
    pub items: Vec<SteerPayload>,
    // A lease transfers its independently allocated payload exactly once.
    pub(crate) _funding: Option<protocol::ContentReservation>,
    pub(crate) return_lease: Option<SteerLeaseReturn>,
}
/// Before the worker installs its execution guard, a dropped grant must return
/// the existing lease obligation. A weak mailbox cannot keep the actor alive.
pub(crate) struct SteerLeaseReturn {
    pub(crate) sender: tokio::sync::mpsc::WeakUnboundedSender<SessionCommand>,
    pub(crate) lease_id: u64,
    pub(crate) armed: bool,
}
impl Drop for SteerLeaseReturn {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(sender) = self.sender.upgrade() {
            // The existing unbounded control mailbox cannot lose this to Full.
            // A closed actor has already terminated; Drop is never Written.
            let _ = sender.send(SessionCommand::ResolveSteerLease {
                lease_id: self.lease_id,
                persisted_prompt_ids: Vec::new(),
                reason: SteerResolveReason::Cancelled,
            });
        }
    }
}
impl SteerLease {
    pub(crate) fn handoff_to_execution_guard(&mut self) {
        if let Some(return_lease) = &mut self.return_lease {
            return_lease.armed = false;
        }
    }
}
impl std::fmt::Debug for SteerLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteerLease")
            .field("lease_id", &self.lease_id)
            .field("target", &self.target)
            .field("items", &self.items)
            .finish_non_exhaustive()
    }
}
impl PartialEq for SteerLease {
    fn eq(&self, other: &Self) -> bool {
        self.lease_id == other.lease_id && self.target == other.target && self.items == other.items
    }
}
impl Eq for SteerLease {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerResolveReason {
    Completed,
    Cancelled,
    PersistenceError,
    WorkerDropped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredQueueItem {
    pub prompt_id: String,
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingTurnTransition {
    Shutdown,
    Delete,
    Cancel { drop_queue: bool, quiet_drop: bool },
    QueueSendNow { prompt_id: String },
    TerminalError,
    Finish,
}

impl PendingTurnTransition {
    fn priority(&self) -> u8 {
        match self {
            Self::Shutdown | Self::Delete => 0,
            Self::Cancel {
                drop_queue: true, ..
            } => 1,
            Self::QueueSendNow { .. } => 2,
            Self::Cancel {
                drop_queue: false, ..
            } => 3,
            Self::TerminalError => 4,
            Self::Finish => 5,
        }
    }
}

pub fn merge_pending_transition(
    current: Option<PendingTurnTransition>,
    incoming: PendingTurnTransition,
) -> PendingTurnTransition {
    match current {
        None => incoming,
        Some(existing) if incoming.priority() < existing.priority() => incoming,
        Some(existing) => existing,
    }
}

/// One configured model the session can switch to. Tandrio fills this from
/// the provider catalog. Shell does not import `tandrio`.
#[derive(Clone, Debug)]
pub struct RouteSnapshot {
    pub route_name: String,
    pub model_id: String,
    pub endpoint: EndpointUpdate,
    pub parallel_tool_calls: Option<bool>,
    pub reasoning: bool,
    pub startup_thinking: Option<ThinkingLevel>,
    pub thinking_map: BTreeMap<ThinkingLevel, String>,
}

/// The effective route and its source are published together for a replacement
/// root session. Catalog refreshes do not change this active configuration.
#[derive(Clone, Debug)]
pub struct RouteConfigSnapshot {
    pub route: RouteSnapshot,
    pub origins: SubagentOrigins,
}

pub type LiveRouteConfig = Arc<Mutex<Option<RouteConfigSnapshot>>>;

#[derive(Clone, Copy)]
pub enum RouteOriginBinding {
    Catalog,
    Startup,
}

pub struct RouteCatalogOrigins {
    pub prompt_cache_enabled: Option<bool>,
    pub providers: BTreeMap<String, ProviderOrigin>,
    pub startup: Option<ProviderOrigin>,
    pub live: LiveRouteConfig,
    /// Replacement-session boot has already bound its stored or fallback route.
    /// A picker refresh leaves this unset and keeps the current source.
    pub bind_active: Option<RouteOriginBinding>,
}

#[cfg(feature = "test-local-accepted")]
#[derive(Debug)]
pub struct LocalAcceptedSnapshot {
    pub local_hold: Option<String>,
    pub active_turn: String,
    pub generation: u64,
    pub running: bool,
    pub queued: usize,
    pub prompt_started: Option<(String, bool)>,
    pub local_finish_sends: Option<(bool, bool)>,
}

#[cfg(feature = "test-local-accepted")]
pub struct LocalFinishPause {
    pub prompt_id: String,
    pub before_text: bool,
    pub reached: oneshot::Sender<bool>,
    pub resume: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

pub enum SessionCommand {
    #[cfg(feature = "test-local-accepted")]
    InspectLocalAccepted {
        respond_to: oneshot::Sender<LocalAcceptedSnapshot>,
        exit_probe: Option<oneshot::Sender<()>>,
        finish_pause: Option<LocalFinishPause>,
    },
    ForkBarrier {
        release: oneshot::Receiver<()>,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    Prompt {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        route: FollowUpRoute,
        respond_to: oneshot::Sender<TurnOutcome>,
        /// Filled by ordinary callers that do not need an insert receipt.
        accepted_to: Option<oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>>,
        /// Owns the sidecar until the chat writer commits or proves it was not inserted.
        client_submission: Option<super::client_prompt::ClientSubmission>,
    },
    SkillPrompt {
        prompt_id: String,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<ImageSpan>,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    /// The manager has already retired undelivered follow-ups under the tree lock.
    InterruptAgent {
        // The mailbox owns this even when the caller abandons its receipt.
        command_pause: tools::CommandPause,
        turn_id: String,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
    },
    Cancel {
        drop_queue: bool,
        quiet_drop: bool,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
    },
    /// Cancel the active turn and drop queued prompts before retiring or deleting
    /// this session. Acknowledge after settlement without recording an interruption.
    CancelForShutdown {
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
    },
    QueueRemove {
        prompt_id: String,
    },
    QueueReorder {
        prompt_id: String,
        delta: i32,
    },
    QueueTake {
        prompt_id: String,
        respond_to: oneshot::Sender<Option<String>>,
    },
    QueueBeginEdit {
        prompt_id: String,
    },
    QueueAbortEdit {
        drain: bool,
    },
    QueueEdit {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        drain: bool,
    },
    /// Save the edit and withdraw any pending injection before resuming the queue.
    QueueEditDeferred {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
    },
    QueueSendNow {
        prompt_id: String,
    },
    /// Interrupt only the turn that was running when the user confirmed.
    QueueInterrupt {
        prompt_id: String,
        expected_target: TurnKey,
    },
    QueueSteer {
        prompt_id: String,
        expected_target: TurnKey,
    },
    CheckBackgroundTurn {
        request: Box<super::background_finish::BackgroundCheck>,
        respond_to: oneshot::Sender<super::background_finish::BackgroundAnswer>,
    },
    CommitBackgroundTurn {
        ticket: Box<super::background_finish::EndTicket>,
        respond_to: oneshot::Sender<super::background_finish::CommitAnswer>,
    },
    ClaimBackgroundInput {
        input: super::background_finish::InputTicket,
        respond_to: oneshot::Sender<super::background_finish::InputClaim>,
    },
    LeasePendingSteers {
        target: TurnKey,
        /// Empty lease closes the running turn's inject window before the worker returns.
        close_if_empty: bool,
        respond_to: oneshot::Sender<Option<SteerLease>>,
    },
    ResolveSteerLease {
        lease_id: u64,
        persisted_prompt_ids: Vec<String>,
        reason: SteerResolveReason,
    },
    Compact {
        focus: Option<String>,
        respond_to: oneshot::Sender<Result<bool, String>>,
    },
    Rewind {
        target: Option<u64>,
        respond_to: oneshot::Sender<RewindReport>,
    },
    GetItems {
        respond_to: oneshot::Sender<Result<chat::HistorySnapshot, String>>,
    },
    Delete {
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    Reconnect {
        operation_id: String,
        server: Option<String>,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    Reload {
        operation_id: String,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SkillsReload {
        operation_id: String,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    ReloadResources {
        operation_id: String,
        local_prompt_id: Option<String>,
        respond_to: oneshot::Sender<Result<String, String>>,
    },
    SetSkillEnabled {
        name: String,
        enabled: bool,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SubmitConfig {
        change: super::SessionConfigChange,
        cancel: tokio_util::sync::CancellationToken,
        respond_to: oneshot::Sender<Result<super::CommittedConfig, String>>,
    },
    ReadConfig {
        respond_to: oneshot::Sender<super::CommittedConfig>,
    },
    SamplingBlocked {
        respond_to: oneshot::Sender<bool>,
    },
    ContextSnapshot {
        respond_to: oneshot::Sender<Result<super::ContextReport, String>>,
    },
    SetModel {
        model: String,
        context_window: Option<u64>,
        max_completion_tokens: Option<u32>,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SetRoute {
        route_name: String,
        model_id: String,
        respond_to: oneshot::Sender<Result<super::RouteChange, String>>,
    },
    SetEffort {
        level: ThinkingLevel,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SetEffortAuto {
        enabled: bool,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    ReplaceRoutes {
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
        origins: Option<RouteCatalogOrigins>,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SetSmallModel {
        small_model: crate::aux_model::SmallModelRoute,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SetAutoCompactThreshold {
        percent: u8,
    },
    ReadAutoCompactThreshold {
        respond_to: oneshot::Sender<u8>,
    },
    #[cfg(test)]
    ScanAgentsAndRolesCandidateForTest {
        reload_roles: bool,
        respond_to: oneshot::Sender<Result<Option<super::reload::AgentsAndRolesCandidate>, String>>,
    },
    SkillsReloadCompleted {
        operation_id: String,
        epoch: u64,
        result: Result<std::sync::Arc<skills::SkillCatalog>, String>,
    },
    ReloadResourcesCompleted {
        operation_id: String,
        epoch: u64,
        agents_roles: Result<Option<super::reload::AgentsAndRolesCandidate>, String>,
        skills: Result<(u64, std::sync::Arc<skills::SkillCatalog>), String>,
    },
    SkillsDirtyRefreshCompleted {
        epoch: u64,
        scanned_epoch: u64,
        result: Result<std::sync::Arc<skills::SkillCatalog>, String>,
    },
    ExtensionCompleted {
        operation_id: String,
        epoch: u64,
        generation: u64,
        kind: ExtensionOperationKind,
        result: Result<(), String>,
        status: ExtensionServerStatus,
        next_generation: u64,
    },
    SnapshotForSubagent {
        respond_to: oneshot::Sender<Result<crate::subagents::ChildSessionConfig, String>>,
    },
    /// Marks or clears [`chat::rewind::CheckpointTaint::Subagent`] on the open parent
    /// checkpoint. Reply only. Do not start a turn from this command.
    ///
    /// A successful mark replies with the open checkpoint id. `rollback` clears that
    /// mark unless the open checkpoint id is `preserve`.
    MarkSubagentTaint {
        reason: String,
        rollback: bool,
        target_checkpoint: Option<u64>,
        preserve: Option<u64>,
        max_epoch: Option<u64>,
        epoch_out: Option<Arc<std::sync::atomic::AtomicU64>>,
        respond_to: oneshot::Sender<Result<u64, String>>,
    },
    PersistAcceptedBackgroundWakeTaint {
        checkpoint_id: u64,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SubmitSubagentPrompt {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        route: FollowUpRoute,
        accept: oneshot::Sender<Result<String, String>>,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    SubmitSubagentUserPrompt {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        skill: Option<HostSubagentSkillMeta>,
        expected_running_turn_id: Option<String>,
        steer_only: bool,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
        accept: oneshot::Sender<Result<String, String>>,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    CancelTurn {
        expected_turn_id: Option<String>,
        respond_to: oneshot::Sender<tools::HostCancelOutcome>,
    },
    /// Waits until cleanup finishes. [`SessionCommand::Shutdown`] stays fire-and-forget.
    ConfirmShutdown {
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    ConfirmShutdownWithReport {
        respond_to: oneshot::Sender<Result<tools::ShutdownCleanupReport, String>>,
    },
    ListTasks {
        respond_to: oneshot::Sender<Result<Vec<tools::TaskRecordSnapshot>, String>>,
    },
    ReadTaskLogPage {
        task_id: String,
        offset: u64,
        length: usize,
        respond_to: oneshot::Sender<Result<tools::TaskLogPage, String>>,
    },
    KillSessionTask {
        task_id: String,
        respond_to: oneshot::Sender<Result<tools::KillOutcome, String>>,
    },
    DrainAgentInbox {
        wake_if_idle: bool,
        turn_id: Option<String>,
        origin_message_id: Option<String>,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
        accept: oneshot::Sender<Result<String, String>>,
    },
    SnapshotForFork {
        respond_to: oneshot::Sender<Result<ForkSnapshot, String>>,
    },
    Shutdown,
    /// Reliable sessions hold the next queued turn until the adapter finishes its barrier.
    ReleaseTurn {
        prompt_id: String,
    },
    /// Reserve a local turn and publish its echo without storing a user item.
    StartLocalQuery {
        prompt_id: String,
        text: String,
        cancel: tokio_util::sync::CancellationToken,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    /// Insert a client user and echo it without starting a sampler turn.
    InsertLocal {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        client_submission: Option<super::client_prompt::ClientSubmission>,
        accepted_to: oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>,
    },
    /// Publish the local reply and the terminal event. Does not release the sampler hold.
    FinishLocal {
        prompt_id: String,
        reply: String,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    /// Drop the local sampler hold. `start_next` is false when the terminal write failed.
    ReleaseLocal {
        prompt_id: String,
        start_next: bool,
    },
    /// Skill prompt that keeps the original client sidecar through expansion.
    SkillClient {
        prompt_id: String,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<ImageSpan>,
        client_submission: super::client_prompt::ClientSubmission,
        accepted_to: oneshot::Sender<Result<chat::PromptAccepted, chat::PromptInsertError>>,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewindReport {
    pub target: Option<u64>,
    pub prompt_text: Option<String>,
    pub had_images: bool,
    pub restored: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub conflicts: Vec<Conflict>,
    pub taints: Vec<CheckpointTaint>,
    pub recovered_transaction: bool,
    pub message: String,
}

impl RewindReport {
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Default::default()
        }
    }

    pub fn conflicts(target: u64, conflicts: Vec<Conflict>) -> Self {
        Self {
            target: Some(target),
            conflicts,
            message: "rewind refused: files were modified outside the session".into(),
            ..Default::default()
        }
    }
}

pub(crate) const STEER_TARGET_ENDED: &str = "steer target ended before injection";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed {
        final_text: String,
    },
    Cancelled,
    /// A user or policy rejected a tool; the prompt was not cancelled.
    PermissionDenied,
    Empty,
    Error {
        message: String,
    },
    StationarityEnded,
    MaxTurnsReached {
        limit: u32,
    },
    Steered {
        target_prompt_id: String,
    },
    /// The turn ended so the user can answer. This is not a completed answer.
    WaitingUser {
        question_id: String,
        message: String,
    },
    /// The prompt itself is rejected. `code` is a JSON-RPC error code.
    RejectedInteraction {
        code: i32,
        message: String,
    },
}
