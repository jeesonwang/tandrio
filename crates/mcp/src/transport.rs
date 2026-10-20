use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub type McpNotificationStream = Pin<Box<dyn Stream<Item = McpNotification> + Send>>;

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

    /// A live receive stream ending means the connection is unusable (including
    /// notification overflow). Optional/unsupported notification sources keep
    /// the default false, so their empty streams do not prevent RPC replies.
    fn notification_eof_is_terminal(&self) -> bool {
        false
    }
}
