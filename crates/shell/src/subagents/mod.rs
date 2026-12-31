mod boot;
mod config;
mod control_slot;
mod control_view;
mod factory;
pub mod fork;
mod inbox;
mod live_metadata;
pub(crate) mod manager;
pub(crate) mod model;
mod model_directives;
pub(crate) use model_directives::{ModelDirectives, TakenOrderedDirective};
mod permission;
mod store;
mod taint;
pub(crate) mod task_policy;
mod tree;

pub use boot::SubagentBoot;
pub use config::{
    default_child_role, definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef,
    ConfigSourceRef, CredentialRef, ForkRequestSurface, PersistedAgentDefinition,
    PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy, ProviderOrigin,
    ReloadConfigError, SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};
pub use control_slot::AgentControlSlot;
pub use control_view::{child_control_for, root_control, AgentControlView};
pub(crate) use factory::ChildSamplerFactory;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use factory::ChildSessionObserver;
pub use factory::{ChildSessionFactory, ReloadRequest, SpawnRequest};
#[cfg(any(test, feature = "test-support"))]
pub use factory::{SpawnPause, SpawnTestGate};
#[cfg(any(test, feature = "test-support"))]
pub use manager::WaitTestHooks;
pub use manager::{AgentInboxDrainerSlot, AgentTreeManager, AgentTreeManagerConfig};
pub use permission::ChildPermissionHandle;
pub use store::{AgentRecord, SubagentStore, AGENT_RECORD_VERSION};
pub use taint::{
    CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, ProvisionalTaintGuard,
    SessionCheckpointTaint, TurnEffectKey, TurnEffectKind, TurnEffectRecord, TurnEffectRecorder,
    TurnEffectState, UserCheckpointTaint, SUBAGENT_TAINT_REASON,
};
