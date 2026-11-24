mod config;
mod control_slot;
mod factory;
mod manager;
mod permission;
mod store;
mod taint;

pub use config::{
    default_child_role, definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef,
    ConfigSourceRef, CredentialRef, PersistedAgentDefinition, PersistedChildConfig,
    PersistedRouteSettings, PersistedSessionPolicy, ProviderOrigin, ReloadConfigError,
    SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};
pub use control_slot::SubagentControlSlot;
pub(crate) use factory::{ChildSamplerFactory, ChildSessionObserver};
pub use factory::{ChildSessionFactory, SpawnPause, SpawnTestGate};
pub(crate) use manager::SUBAGENT_TAINT_REASON;
pub use manager::{SubagentBoot, SubagentManager, SubagentParent, WaitTestHooks};
pub use permission::ChildPermissionHandle;
pub use store::{SubagentRecord, SubagentStore};
pub use taint::{
    CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, InMemoryTurnEffectRecorder,
    ProvisionalTaintGuard, SessionCheckpointTaint, TurnEffectKey, TurnEffectKind,
    TurnEffectRecord, TurnEffectRecorder, TurnEffectState, UserCheckpointTaint,
    V2_SUBAGENT_TAINT_REASON,
};
