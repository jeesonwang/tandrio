use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chat::rewind::{CheckpointTaint, Conflict};
use protocol::{ConversationItem, ImageRef, ImageSpan, ThinkingLevel};
use sampler::EndpointUpdate;
use tokio::sync::oneshot;

use super::ExtensionServerStatus;
use crate::subagents::{ChildSessionConfig, ProviderOrigin, SubagentOrigins};

#[derive(Clone, Debug)]
pub struct NextAgentTurn {
    pub turn_id: String,
    pub origin_message_id: Option<String>,
    pub execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

#[async_trait]
pub trait AgentInboxDrainer: Send + Sync {
    async fn drain_ready(
        &self,
        for_running_turn: bool,
        close_if_empty: bool,
        turn_id: &str,
    ) -> Result<usize, String>;
    fn on_sampling_submitted(&self, message_ids: &[String]);
    fn on_turn_finished_and_claim_next(
        &self,
        finished_turn_id: &str,
        outcome: &TurnOutcome,
        allow_chain: bool,
    ) -> Option<NextAgentTurn>;
}

#[derive(Clone, Debug)]
pub struct ForkSnapshot {
    pub items: Vec<ConversationItem>,
    pub is_mid_turn: bool,
    pub session_path: PathBuf,
    pub child_config: ChildSessionConfig,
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
    },
    Skill {
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<ImageSpan>,
    },
    BackgroundWake,
    AgentWake {
        turn_id: String,
        origin_message_id: Option<String>,
        execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnKey {
    pub prompt_id: String,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FollowUpRoute {
    Queue,
    SteerCurrent { expected_target: TurnKey },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteerPayload {
    pub prompt_id: String,
    pub text: String,
    pub image_spans: Vec<ImageSpan>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteerLease {
    pub lease_id: u64,
    pub target: TurnKey,
    pub items: Vec<SteerPayload>,
}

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
    pub providers: BTreeMap<String, ProviderOrigin>,
    pub startup: Option<ProviderOrigin>,
    pub live: LiveRouteConfig,
    /// Replacement-session boot has already bound its stored or fallback route.
    /// A picker refresh leaves this unset and keeps the current source.
    pub bind_active: Option<RouteOriginBinding>,
}

pub enum SessionCommand {
    Prompt {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        route: FollowUpRoute,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    SkillPrompt {
        prompt_id: String,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<ImageSpan>,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    Cancel {
        drop_queue: bool,
        quiet_drop: bool,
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
    QueueSendNow {
        prompt_id: String,
    },
    QueueSteer {
        prompt_id: String,
        expected_target: TurnKey,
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
        respond_to: oneshot::Sender<Result<Vec<protocol::ConversationItem>, String>>,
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
    SetSkillEnabled {
        name: String,
        enabled: bool,
        respond_to: oneshot::Sender<Result<(), String>>,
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
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    SetEffort {
        level: ThinkingLevel,
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    ReplaceRoutes {
        routes: Vec<RouteSnapshot>,
        default_thinking_level: ThinkingLevel,
        origins: Option<RouteCatalogOrigins>,
        respond_to: oneshot::Sender<()>,
    },
    SetAutoCompactThreshold {
        percent: u8,
    },
    ReadAutoCompactThreshold {
        respond_to: oneshot::Sender<u8>,
    },
    SkillsReloadCompleted {
        operation_id: String,
        epoch: u64,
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
        preserve: Option<u64>,
        respond_to: oneshot::Sender<Result<u64, String>>,
    },
    SubmitSubagentPrompt {
        prompt_id: String,
        text: String,
        image_spans: Vec<ImageSpan>,
        route: FollowUpRoute,
        accept: oneshot::Sender<Result<String, String>>,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    /// Persists one parent notice. The same `(agent_id, submission_id)` returns the
    /// existing receipt and does not append a second item.
    ///
    /// `before_announce` runs after the notice is durable and before waiters wake.
    AppendSubagentNotice {
        notice: protocol::SubagentNoticeDraft,
        before_announce: Option<Box<dyn FnOnce() + Send + Sync>>,
        respond_to: oneshot::Sender<Result<protocol::SubagentNoticeReceipt, String>>,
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
    BackgroundActiveBash {
        respond_to: oneshot::Sender<Result<String, tools::TransferError>>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed { final_text: String },
    Cancelled,
    Empty,
    Error { message: String },
    StationarityEnded,
    MaxTurnsReached { limit: u32 },
    Steered { target_prompt_id: String },
}
