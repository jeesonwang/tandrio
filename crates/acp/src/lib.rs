//! ACP agent adapter.

mod agent;
mod client_fs;
mod client_terminal;
mod error;
mod events;
mod factory;
mod gateway;
mod limits;
mod mcp;
mod permission;
mod protocol;
mod resources;
mod sdk_transport;
mod session;
mod session_lifecycle;
mod transport;

pub use ::protocol::{ContentBudget, CONNECTION_CONTENT_BYTES};
pub use chat::SessionStorageLayout;
pub use client_fs::{select_file_backend, ClientFileBackend, FsCaps};
pub use client_terminal::{
    select_command_backend, ClientTerminalBackend, TerminalCaps, TerminalDisplay, TerminalHelper,
    TerminalLeaseRegistry, TransferredTerminal,
};
pub use error::{AcpResult, ProtocolError};
pub use factory::{
    FactoryContext, ProviderEndpointOverride, ProviderOverlaySnapshot, SecretHeaders,
    SessionBindings, SessionFactory, SessionSetup, SessionStart, ShellSessionFactory,
};
pub use gateway::{run_stdio, AcpServerOptions, ClientPeer, Gateway, WorkspaceProfile};
pub use limits::ServerLimits;
pub use protocol::{response_flush_key, ProtocolFlavor};
pub use resources::{
    CleanupReport, OwnedResource, ResourceCleanupError, ResourceId, ResourceLease, ResourceRegistry,
};
pub use sdk_transport::{GatedWrite, SdkTransportControl, TransportBudgetSnapshot, WriteTicket};
pub use session::RuntimeSession;
pub use session_lifecycle::SessionLifecycleService;
pub use transport::{
    ClientMethod, ConnectionId, InboundBudget, OrderedOutbox, OutboundAction, ResourceOwner,
    RpcToken,
};
