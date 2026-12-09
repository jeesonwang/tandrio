//! ACP agent adapter.

// The SDK handler chain checks Send through the session and MCP runtime types.
#![recursion_limit = "256"]

mod processing;

mod agent;
mod observability;
pub use observability::{
    ClientObservability, CompactionEffect, CompactionPhase, CompactionProjection, CompactionReject,
    CostReject, InfoPatch, SessionInfoRecord, SessionObservability, UsageRecord, VerifiedCost,
    BOOLEAN_PRODUCT_SETTING,
};
mod commands;
mod extensions;
mod interaction;
pub use commands::{available_command_names, AvailableCommand, CommandCatalog, CommandExecutor};
pub use interaction::SecureEntryUrl;
mod client_fs;
mod client_terminal;
mod config;
mod content;
#[cfg(any(test, feature = "test-support"))]
pub use config::reject_next_config_update_for;
pub use config::{
    legacy_model_change, legacy_model_id, legacy_model_selection, ConfigCapabilities, ConfigView,
    LegacyModelState, LegacySetModelRequest, LegacySetModelResponse,
};
mod error;
mod events;
mod factory;
mod gateway;
mod limits;
mod mcp;
mod mcp_tunnel;
pub use mcp_tunnel::{AcpMcpPeer, AcpMcpRegistry, AcpMcpTransport, TunnelLease};
mod history;
mod permission;
mod protocol;
mod remote_helper;
mod resources;
mod sdk_transport;
mod session;
mod session_catalog;
mod session_lifecycle;
mod session_transactions;
mod stdio;
pub use stdio::StdioCleanupStatus;
mod subagents;
pub use history::{HistoryProjector, ReplayStart, ReplayTicket};
#[cfg(any(test, feature = "test-support"))]
pub use subagents::script_child_notify_faults;
mod projection;
#[cfg(any(test, feature = "test-support"))]
pub use projection::fail_journal_appends_with_text;
#[cfg(any(test, feature = "test-support"))]
pub use projection::{fail_next_fallback_commits, fail_next_journal_appends};
pub use session_catalog::{SessionCatalogService, SessionPage};
#[cfg(feature = "test-support")]
pub use shell::{
    fail_next_compaction_identity, script_compaction_notify_faults, CompactionNotifyFault,
};
mod transport;

pub use ::protocol::{ContentBudget, CONNECTION_CONTENT_BYTES};
pub use chat::SessionStorageLayout;
pub use client_fs::{
    select_file_backend, with_standalone_reader, with_standalone_reader_and_images,
    ClientFileBackend, FsCaps,
};
pub use client_terminal::{
    select_command_backend, ClientTerminalBackend, TerminalCaps, TerminalDisplay, TerminalHelper,
    TerminalLeaseRegistry, TransferredTerminal,
};
pub use error::{AcpResult, ProtocolError};
pub use factory::{
    persist_session_manifest, project_runtime_session, CatalogAccess, FactoryContext,
    ProviderEndpointOverride, ProviderOverlaySnapshot, SecretHeaders, SessionBindings,
    SessionFactory, SessionSetup, SessionStart, ShellSessionFactory,
};
pub use gateway::{run_stdio, AcpServerOptions, ClientPeer, Gateway, WorkspaceProfile};
pub use limits::ServerLimits;
pub use protocol::{response_flush_key, ProtocolFlavor};
pub use resources::{
    CleanupReport, OwnedResource, ResourceCleanupError, ResourceId, ResourceLease, ResourceRegistry,
};
#[cfg(any(test, feature = "test-support"))]
pub use sdk_transport::TransportBudgetSnapshot;
pub use sdk_transport::{GatedWrite, SdkTransportControl, WriteTicket};
pub use session::{RuntimeSession, SessionCell};
pub use session_lifecycle::SessionLifecycleService;
pub use transport::{
    ClientMethod, ConnectionId, InboundBudget, OrderedOutbox, OutboundAction, ResourceOwner,
    RpcToken,
};

pub use content::{ContentNormalizer, InputCapabilities, PreparedPrompt, WireContent};

mod auth;
mod auth_wire;
mod providers;
pub use auth::{
    AuthError, ConnectionAuth, CredentialSource, CredentialState, ListedProvider,
    CONFIGURED_CREDENTIALS,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use auth_wire::{arm_auth_commit_gate, AuthCommitGate};
#[doc(hidden)]
pub use auth_wire::{TerminalAuthHandoff, TerminalAuthHandoffError};
pub use providers::{
    map_wire_api, wire_api_label, ProviderOverlay, PublicProvider, REDACTED_BASE_URL,
};
