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
    SubagentWriteReceipt, SubagentWriteStatus,
    config_save_fault, CommittedConfig, PermissionMode, SessionConfigChange, CONFIG_COMMITTED_DIRECTORY_SYNC_FAILED,
    clamp_retained_thinking, interjection_reminder, merge_pending_transition,
    route_snapshot_from_sampler, sampler_config_from_route, session_event_channel, ChangesError,
    ChangesLedger, ClientSubmission, CompactPolicy, EventDeliveryPolicy, ExtensionOperationKind,
    ExtensionOps, ExtensionServerStatus, ExtensionSnapshot, FollowUpRoute, InjectTestPause,
    NoticeAnnounceHold, NoticePublishHold, PendingTurnTransition, QueuedKind, QueuedPromptView,
    RestoredQueueItem, RewindRecheckHold, RewindReport, RewindState, RewindTestHold, RouteSnapshot,
    RunningTurn, SessionCommand, SessionEvent, SessionEventReceiver, SessionEventSender, EventWriteToken,
    SessionHandle, SessionOperation, SharedSamplerEvents, SteerLease, SteerPayload,
    SteerResolveReason, StopCause, SubagentAcceptSendHold, SubmittedOperation, SubmittedSkill,
    SubscribeError, TurnCtx, TurnKey, TurnOutcome, TurnPreparation, TurnRequest, INTERJECTION_NOTE,
    SUBAGENT_FOLLOWUP_NOTE, SUMMARY_BUDGET_RESERVE_TOKENS, UNFINISHED_TASKS_REMINDER,
};
pub use skills::{SkillDiagnostic, SkillInfo, SkillsConfig};
pub use subagents::{
    definition_fingerprint, ChildConfigResolver, ChildPermissionHandle, ChildSessionConfig,
    ChildSessionFactory, ConfigRef, ConfigSourceRef, CredentialRef, PersistedAgentDefinition,
    PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy, ProviderOrigin,
    ReloadConfigError, SpawnPause, SpawnTestGate, SubagentBoot, SubagentControlSlot,
    SubagentManager, SubagentOrigins, SubagentParent, SubagentRecord, SubagentStore, WaitTestHooks,
};
pub use tools::{SubagentError, SubagentStatus};

mod fork;
pub use fork::freeze_disk_tree;
