use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub type McpNotificationStream = Pin<Box<dyn Stream<Item = McpNotification> + Send>>;
pub type McpReverseStream = Pin<Box<dyn Stream<Item = McpReverseRequest> + Send>>;

/// A server-to-client request observed on an injected transport.
#[derive(Debug, Clone, PartialEq)]
pub struct McpReverseRequest {
    pub id: Value,
    pub method: String,
    pub params: Option<Value>,
    pub origin: McpReverseOrigin,
}

/// Local, non-wire association. Absent or unassociated origins are not a turn guess.
#[derive(Debug, Clone, PartialEq)]
pub enum McpReverseOrigin {
    Outbound(Value),
    Unassociated,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpNotification {
    pub method: String,
    pub params: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("mcp rpc error {code}: {message}")]
pub struct McpRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl McpRpcError {
    pub fn cancelled() -> Self {
        Self {
            code: -32800,
            message: "cancelled".into(),
            data: None,
        }
    }

    pub fn new(code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            code,
            message: message.into(),
            data,
        }
    }
}

#[async_trait]
pub trait McpMessageTransport: Send + Sync {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        cancel: CancellationToken,
    ) -> Result<Value, McpRpcError>;

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpRpcError>;

    fn notification_stream(&self) -> McpNotificationStream;

    /// Server requests. The default stream stays pending so it is not an EOF.
    fn reverse_requests(&self) -> McpReverseStream {
        Box::pin(futures::stream::pending())
    }

    /// Live consumers of a shared tunnel. One consumer is an unambiguous owner.
    fn reverse_consumers(&self) -> usize {
        1
    }

    /// Deliver a response to the reverse request with this id. Unknown ids fail.
    async fn respond_reverse(
        &self,
        _id: Value,
        _result: Result<Value, McpRpcError>,
    ) -> Result<(), McpRpcError> {
        Err(McpRpcError::new(
            -32602,
            "reverse request is not owned by this connection",
            None,
        ))
    }

    /// A live receive stream ending means the connection is unusable (including
    /// notification overflow). Optional/unsupported notification sources keep
    /// the default false, so their empty streams do not prevent RPC replies.
    fn notification_eof_is_terminal(&self) -> bool {
        false
    }
}
