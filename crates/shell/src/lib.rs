mod discovery_backend;
mod extensions;
mod host;
pub mod session;
pub mod slash_commands;
mod subagents;

pub use extensions::{skill_extension_context, ExtensionRuntime, ExtensionTurnSnapshot};
pub use host::{AgentHost, HostError, SessionInheritance, SessionWiring, ToolBackends};
pub use mcp::{McpServerConfig, McpServerInfo, McpServerStatus};
pub use sampler::SamplerConfig;
pub use session::{
    clamp_retained_thinking, config_save_fault, fail_next_compaction_identity,
    interjection_reminder, merge_pending_transition, route_snapshot_from_sampler,
    sampler_config_from_route, script_compaction_notify_faults, session_event_channel,
    ChangesError, ChangesLedger, ChildCompletionAdmission, ClientPromptReceipts, ClientSubmission,
    CommittedConfig, CompactPolicy, CompactionNotifyFault, CompactionSummaryOp, CompactionTerminal,
    EventDeliveryPolicy, EventPresentation, EventProcessingAdmission, EventProcessingEstimate,
    EventRetainedOwner, EventWriteToken, ExtensionOperationKind, ExtensionOps,
    ExtensionServerStatus, ExtensionSnapshot, FollowUpRoute, InjectTestPause, NoticeAnnounceHold,
    NoticePublishHold, OutputBarrierReceipt, PendingTurnTransition, PermissionMode,
    PresentationAssociation, PresentationSource, QueuePreviews, QueuedKind, QueuedPromptView,
    RestoredQueueItem, RewindRecheckHold, RewindReport, RewindState, RewindTestHold, RouteSnapshot,
    RunningTurn, SessionCommand, SessionConfigChange, SessionEvent, SessionEventReceiver,
    SessionEventSender, SessionHandle, SessionOperation, SharedSamplerEvents, SteerLease,
    SteerPayload, SteerResolveReason, StopCause, SubagentAcceptSendHold, SubagentWriteReceipt,
    SubagentWriteStatus, SubmittedOperation, SubmittedSkill, SubscribeError, TurnCtx, TurnKey,
    TurnOutcome, TurnPreparation, TurnRequest, COMPACTION_TERMINAL_UNDELIVERED,
    CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED, INTERJECTION_NOTE, SUBAGENT_FOLLOWUP_NOTE,
    SUMMARY_BUDGET_RESERVE_TOKENS, UNFINISHED_TASKS_REMINDER,
};
pub use skills::{SkillDiagnostic, SkillInfo, SkillsConfig};
pub use subagents::{
    definition_fingerprint, ChildConfigResolver, ChildPermissionHandle, ChildSessionConfig,
    ChildSessionFactory, ConfigRef, ConfigSourceRef, CredentialRef, PersistedAgentDefinition,
    PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy, ProviderOrigin,
    ReloadConfigError, SpawnPause, SpawnTestGate, SubagentBoot, SubagentControlSlot,
    SubagentManager, SubagentOrigins, SubagentParent, SubagentRecord, SubagentStore, WaitTestHooks,
};
#[doc(hidden)]
pub use subagents::{
    observe_managers_for_test, ManagerTestAccess, ManagerTestObserver, StopDiagnosticTestWatch,
};
pub use tools::{SubagentError, SubagentStatus};

mod fork;
pub use fork::freeze_disk_tree;
