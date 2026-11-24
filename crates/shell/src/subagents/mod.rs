mod boot;
mod config;
mod control_slot;
mod control_view;
mod factory;
pub mod fork;
mod inbox;
mod manager;
mod permission;
mod store;
mod taint;
mod tree;

#[allow(unused_imports)]
pub use boot::SubagentBootV2;
pub use config::{
    default_child_role, definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef,
    ConfigSourceRef, CredentialRef, PersistedAgentDefinition, PersistedChildConfig,
    PersistedRouteSettings, PersistedSessionPolicy, ProviderOrigin, ReloadConfigError,
    SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};
pub use control_slot::SubagentControlSlot;
#[allow(unused_imports)]
pub use control_slot::AgentControlSlot;
#[allow(unused_imports)]
pub use control_view::{child_control_for, root_control, AgentControlView};
pub(crate) use factory::{ChildSamplerFactory, ChildSessionObserver};
#[allow(unused_imports)]
pub use factory::{
    ChildSessionFactory, SpawnPause, SpawnTestGate, StagedChildArtifacts, StagedSpawnFilesGuard,
    V2ReloadRequest, V2SpawnRequest, V2SpawnedChild,
};
#[allow(unused_imports)]
pub use inbox::{ActivityEvent, AgentEnvelope, DeliveryTiming, NodeActivityLog, NodeInbox};
pub(crate) use manager::SUBAGENT_TAINT_REASON;
#[allow(unused_imports)]
pub use manager::{
    AgentInboxDrainerSlot, AgentTreeManager, AgentTreeManagerConfig, PendingSpawnGuard,
};
pub use manager::{SubagentBoot, SubagentManager, SubagentParent, WaitTestHooks};
pub use permission::ChildPermissionHandle;
#[allow(unused_imports)]
pub use store::{AgentRecordV2, AGENT_RECORD_V2_VERSION};
pub use store::{SubagentRecord, SubagentStore};
pub use taint::{
    CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, InMemoryTurnEffectRecorder,
    ProvisionalTaintGuard, SessionCheckpointTaint, TurnEffectKey, TurnEffectKind,
    TurnEffectRecord, TurnEffectRecorder, TurnEffectState, UserCheckpointTaint,
    V2_SUBAGENT_TAINT_REASON,
};
#[allow(unused_imports)]
pub use tree::{
    AdmissionMode, CachedOpResult, EvictionCandidate, ExecutionPermit, IdempotencyKey, OpAdmission,
    OpAttemptToken, OpFingerprint, OpGuard, OpWaiter, PathEntry, PathReservationGuard,
    RawOpAdmission, ResidencySlotGuard, ResidentRuntime, TerminalDisposition, TreeAdmissionFence,
    TreeNode, TreeState,
};
