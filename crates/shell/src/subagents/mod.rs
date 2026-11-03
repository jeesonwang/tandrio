mod config;
mod control_slot;
mod factory;
mod live_metadata;
pub(crate) mod manager;
mod permission;
mod store;

pub use config::{
    definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    CredentialRef, PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings,
    PersistedSessionPolicy, ProviderOrigin, ReloadConfigError, SubagentOrigins,
};
pub use control_slot::SubagentControlSlot;
pub(crate) use factory::{ChildSamplerFactory, ChildSessionObserver};
pub use factory::{ChildSessionFactory, SpawnPause, SpawnTestGate};
pub(crate) use manager::SUBAGENT_TAINT_REASON;
#[doc(hidden)]
pub use manager::{
    observe_managers_for_test, ManagerTestAccess, ManagerTestObserver, StopDiagnosticTestWatch,
};
pub use manager::{SubagentBoot, SubagentManager, SubagentParent, WaitTestHooks};
pub use permission::ChildPermissionHandle;
pub use store::{SubagentRecord, SubagentStore};
