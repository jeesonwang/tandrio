mod boot;
mod config;
mod control_slot;
mod control_view;
mod factory;
pub mod fork;
mod inbox;
mod live_metadata;
pub(crate) mod manager;
mod permission;
mod store;
mod taint;
mod tree;

#[allow(unused_imports)]
pub use boot::SubagentBoot;
pub use config::{
    default_child_role, definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef,
    ConfigSourceRef, CredentialRef, PersistedAgentDefinition, PersistedChildConfig,
    PersistedRouteSettings, PersistedSessionPolicy, ProviderOrigin, ReloadConfigError,
    SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};
#[allow(unused_imports)]
pub use control_slot::AgentControlSlot;
#[allow(unused_imports)]
pub use control_view::{child_control_for, root_control, AgentControlView};
pub(crate) use factory::{ChildSamplerFactory, ChildSessionObserver};
#[allow(unused_imports)]
pub use factory::{
    ChildSessionFactory, ReloadRequest, SpawnPause, SpawnRequest, SpawnTestGate, SpawnedChild,
    StagedChildArtifacts, StagedSpawnFilesGuard,
};
#[allow(unused_imports)]
pub use inbox::{ActivityEvent, AgentEnvelope, DeliveryTiming, NodeActivityLog, NodeInbox};
#[allow(unused_imports)]
pub use manager::{
    AgentInboxDrainerSlot, AgentTreeManager, AgentTreeManagerConfig, WaitTestHooks,
};
pub use permission::ChildPermissionHandle;
#[allow(unused_imports)]
pub use store::{AgentRecord, SubagentStore, AGENT_RECORD_VERSION};
pub use taint::{
    CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, InMemoryTurnEffectRecorder,
    ProvisionalTaintGuard, SessionCheckpointTaint, TurnEffectKey, TurnEffectKind,
    TurnEffectRecord, TurnEffectRecorder, TurnEffectState, UserCheckpointTaint,
    SUBAGENT_TAINT_REASON,
};
#[allow(unused_imports)]
pub use tree::{
    AdmissionMode, CachedOpResult, EvictionCandidate, ExecutionPermit, IdempotencyKey, OpAdmission,
    OpAttemptToken, OpFingerprint, OpGuard, OpWaiter, PathEntry, PathReservationGuard,
    RawOpAdmission, ResidencySlotGuard, ResidentRuntime, TerminalDisposition, TreeAdmissionFence,
    TreeNode, TreeState,
};
