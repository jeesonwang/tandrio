//! Migration checks for removed 0.1.x embedding calls.
//! Each example must fail independently so a stale method cannot be hidden by another error.
//!
//! ```compile_fail,E0599
//! fn legacy(w: shell::SessionWiring) { let _ = w.with_service_handoff(true); }
//! ```
//!
//! ```compile_fail,E0599
//! fn legacy(h: &shell::SessionHandle) { let _ = h.authorize_retained_service("worker", "b-42", true); }
//! ```
//!
//! ```compile_fail,E0599
//! let _ = shell::SessionHandle::revoke_retained_service;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = shell::SessionHandle::authorize_supervised_stop;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = shell::SessionHandle::revoke_supervised_stop;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = shell::AgentTreeManager::authorize_retained_service;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = shell::AgentTreeManager::revoke_retained_service;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = shell::AgentTreeManager::authorize_supervised_stop;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = shell::AgentTreeManager::revoke_supervised_stop;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = tools::TaskDirectory::authorize_service;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = tools::TaskDirectory::revoke_service;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = tools::TaskDirectory::authorize_supervision;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = tools::TaskDirectory::revoke_supervision;
//! ```

mod agents_md;
pub mod aux_model;
mod discovery_backend;
mod extensions;
mod host;
mod prompt_environment;
pub mod role_discovery;
pub mod session;
pub mod slash_commands;
mod subagents;

pub use aux_model::{
    classify_approval, classify_difficulty, generate_session_title, ApprovalRequestBudget,
    ApprovalStage, ApprovalVerdict, AuxCallOptions, AuxLlmClient, AuxLlmError, AuxLlmFailure,
    AuxModelRole, AuxModelRouter, AuxResponseContract, DifficultyLevel, MainRouteReader,
    PendingApprovalContext, SamplerAuxClient, SmallModelRoute,
};

pub use extensions::{
    build_turn_extension_context, skill_extension_context, ExtensionRuntime, ExtensionTurnSnapshot,
};
pub use host::{
    AgentHost, ExtensionWiring, HostError, PromptStartupWiring, RouteWiring, RuntimeWiring,
    SessionInheritance, SessionWiring, SubagentWiring, ToolBackends, WorkspaceTrust,
    WorkspaceTrustSource, WorkspaceWiring,
};
pub use mcp::{McpServerConfig, McpServerInfo, McpServerStatus};
pub use sampler::SamplerConfig;
pub use session::{
    allocate, clamp_retained_thinking, format_runtime_compaction_reminder,
    initialize_empty_changes_ledger, interjection_reminder, merge_pending_transition,
    route_snapshot_from_sampler, sampler_config_from_route, session_event_channel, space,
    AgentEventCorrelation, AgentInboxDrainer, Breakdown, CacheUsageSnapshot, ChangesError,
    ChangesLedger, ChildCompletionAdmission, ClientPromptReceipts, ClientSubmission,
    ClientTurnCancel, CommittedConfig, CompactPolicy, CompactionSummaryOp, CompactionTerminal,
    ContextReport, DeleteError, DeliverySource, DeliveryState, EventDeliveryPolicy,
    EventPresentation, EventProcessingAdmission, EventProcessingEstimate, EventRetainedOwner,
    EventWriteToken, ExtensionOperationKind, ExtensionOps, ExtensionServerStatus,
    ExtensionSnapshot, FinalizedTurn, FollowUpRoute, ForkSnapshot, FrozenTurn, GuidanceHandoff,
    InboxProbe, NextAgentTurn, OutputBarrierReceipt, PendingApprovalGuidance,
    PendingTurnTransition, PermissionMode, PresentationAssociation, PresentationSource, PromptRow,
    QueuePreviews, QueuedKind, QueuedPromptView, RestoredQueueItem, RewindPreview, RewindReport,
    RewindState, RoleOutput, RouteChange, RouteSnapshot, RunningTurn, SessionCommand,
    SessionConfigChange, SessionEvent, SessionEventReceiver, SessionEventSender, SessionHandle,
    SessionOperation, SessionTaskCoordinator, SessionTaskRecord, SharedSamplerEvents, SourceRow,
    Space, SteerLease, SteerPayload, SteerResolveReason, StopCause, SubagentHostHandle,
    SubagentWriteReceipt, SubagentWriteStatus, SubmittedOperation, SubmittedResourcesReload,
    SubmittedSkill, SubscribeError, TerminalDelivery, TreeCleanupCoordinator, TurnCtx, TurnKey,
    TurnOutcome, TurnPreparation, TurnRequest, COMPACTION_TERMINAL_UNDELIVERED,
    CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED, CONTEXT_UNAVAILABLE, INTERJECTION_NOTE,
    SUBAGENT_FOLLOWUP_NOTE, SUMMARY_BUDGET_RESERVE_TOKENS, UNFINISHED_TASKS_REMINDER,
};
#[cfg(any(test, feature = "test-support"))]
pub use session::{
    config_save_fault, fail_next_compaction_identity, script_compaction_notify_faults,
    CompactionNotifyFault, ContextSnapshotReadHold, InjectTestPause, RewindRecheckHold,
    RewindTestHold, SubagentAcceptSendHold, TurnTestHooks,
};
pub use skills::{
    DiscoverySource, SkillDiagnostic, SkillInfo, SkillSourceEntry, SkillSourceError, SkillsConfig,
};
pub use subagents::{
    child_control_for, default_child_role, definition_fingerprint, root_control, AgentControlSlot,
    AgentControlView, AgentInboxDrainerSlot, AgentRecord, AgentTreeManager, AgentTreeManagerConfig,
    CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, ChildConfigResolver,
    ChildPermissionHandle, ChildSessionConfig, ChildSessionFactory, ConfigRef, ConfigSourceRef,
    CredentialRef, PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings,
    PersistedSessionPolicy, ProviderOrigin, ProvisionalTaintGuard, ReloadConfigError,
    ReloadRequest, SessionCheckpointTaint, SpawnRequest, SubagentBoot, SubagentOrigins,
    SubagentStore, TurnEffectKey, TurnEffectKind, TurnEffectRecord, TurnEffectRecorder,
    TurnEffectState, UserCheckpointTaint, AGENT_RECORD_VERSION, DEFAULT_MAX_RESIDENT_SUBAGENTS,
    SUBAGENT_TAINT_REASON,
};
#[cfg(any(test, feature = "test-support"))]
pub use subagents::{SpawnPause, SpawnTestGate, WaitTestHooks};
pub use tools::{
    AgentControl, AgentSnapshot, AgentStatus, HostCancelOutcome, ShutdownCleanupReport,
    SubagentError, SubagentUserSubmitOutcome, ToolScope, TreeCleanupReport, WaitBounds,
};

mod fork;
pub use fork::{freeze_disk_tree, ForkHandle, ForkHistoryError};
