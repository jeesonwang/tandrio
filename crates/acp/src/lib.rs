//! ACP agent adapter.

mod error;
mod limits;
mod protocol;

pub use error::{AcpResult, ProtocolError};
pub use limits::ServerLimits;
pub use protocol::ProtocolFlavor;
