//! ACP agent adapter.

mod error;
mod limits;
mod protocol;
mod sdk_transport;

pub use error::{AcpResult, ProtocolError};
pub use limits::ServerLimits;
pub use protocol::ProtocolFlavor;
pub use sdk_transport::{GatedWrite, SdkTransportControl, TransportBudgetSnapshot, WriteTicket};
