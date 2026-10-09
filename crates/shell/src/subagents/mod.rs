mod config;
mod factory;
mod manager;
mod store;

pub use config::{
    definition_fingerprint, ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef,
    CredentialRef, PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings,
    PersistedSessionPolicy, ReloadConfigError,
};
pub use factory::{ChildSessionFactory, SpawnPause, SpawnTestGate};
pub use manager::{SubagentBoot, SubagentManager, SubagentParent, WaitTestHooks};
pub(crate) use manager::SUBAGENT_TAINT_REASON;
pub use store::{SubagentRecord, SubagentStore};
