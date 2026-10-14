use agent_client_protocol_schema::ProtocolVersion;

/// ACP protocol version selected for one connection.
///
/// This is not the `agent-client-protocol` crate version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolFlavor {
    V1,
    V2,
}

impl ProtocolFlavor {
    pub const fn version(self) -> u32 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }

    pub const fn protocol_version(self) -> ProtocolVersion {
        match self {
            Self::V1 => ProtocolVersion::V1,
            Self::V2 => ProtocolVersion::V2,
        }
    }
}
