//! Shared transaction validation and protocol error mapping.
use crate::{AcpResult, ProtocolError};
pub(crate) fn validate_id(id: &str) -> AcpResult<()> {
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err(ProtocolError::invalid_params("invalid session id"));
    }
    Ok(())
}
pub(crate) fn cancelled() -> ProtocolError {
    ProtocolError::new(
        ProtocolError::REQUEST_CANCELLED,
        "session transaction cancelled",
    )
}
pub(crate) fn transaction_error(error: chat::ChatError) -> ProtocolError {
    match error {
        chat::ChatError::WriterActive => ProtocolError::invalid_request("session writer is active"),
        chat::ChatError::PersistenceFailed(message) if message == "unknown session" => {
            ProtocolError::new(ProtocolError::RESOURCE_NOT_FOUND, "unknown session")
        }
        _ => ProtocolError::internal(error.to_string()),
    }
}
