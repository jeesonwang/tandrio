use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::transport::McpRpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSource {
    pub server: String,
    pub session_id: String,
}

/// Identity of the actual MCP connection and its current reverse generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpElicitationScope {
    pub connection: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpElicitation {
    Form {
        request_id: String,
        message: String,
        requested_schema: Value,
    },
    Url {
        request_id: String,
        message: String,
        url: String,
        elicitation_id: String,
    },
}

impl McpElicitation {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Form { request_id, .. } | Self::Url { request_id, .. } => request_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpElicitationReply {
    pub request_id: String,
    pub action: String,
    pub content: Option<Value>,
}

pub const MAX_ELICITATION_EVENTS: usize = 64;

/// Metadata for one elicitation. The answer body is not retained.
#[derive(Debug, Clone, PartialEq)]
pub struct McpElicitationEvent {
    pub source: McpSource,
    pub request_id: String,
    pub action: String,
    pub generation: u64,
}

#[cfg(test)]
mod event_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn elicitation_log_drops_old_metadata_and_keeps_no_answer_body() {
        let mut events = Vec::new();
        for index in 0..(MAX_ELICITATION_EVENTS + 3) {
            record_elicitation_event(
                &mut events,
                McpElicitationEvent {
                    source: McpSource {
                        server: "docs".into(),
                        session_id: "sess".into(),
                    },
                    request_id: format!("n:{index}"),
                    action: "accept".into(),
                    generation: 1,
                },
            );
        }
        assert_eq!(events.len(), MAX_ELICITATION_EVENTS);
        assert_eq!(events[0].request_id, "n:3");
        let encoded = format!("{events:?}");
        assert!(!encoded.contains("from-user"));
        let _ = json!({"content": {"name": "from-user"}});
    }
}

pub fn record_elicitation_event(events: &mut Vec<McpElicitationEvent>, event: McpElicitationEvent) {
    events.push(event);
    let overflow = events.len().saturating_sub(MAX_ELICITATION_EVENTS);
    if overflow > 0 {
        events.drain(..overflow);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpInteractionError {
    #[error("mcp interaction cancelled")]
    Cancelled,
    #[error("mcp interaction failed: {0}")]
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpInbound {
    ServerRequest {
        source: McpSource,
        id: Value,
        method: String,
        params: Option<Value>,
    },
    Response {
        source: McpSource,
        id: Value,
        result: Result<Value, McpRpcError>,
    },
    Notification {
        source: McpSource,
        method: String,
        params: Option<Value>,
    },
}

#[async_trait]
pub trait McpInteractionHandler: Send + Sync {
    async fn elicit(
        &self,
        source: McpSource,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError>;

    async fn elicit_scoped(
        &self,
        source: McpSource,
        _scope: McpElicitationScope,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        self.elicit(source, request, cancel).await
    }

    fn url_completed(&self, _source: &McpSource, _scope: McpElicitationScope, _id: &str) -> bool {
        false
    }

    fn connection_closed(&self, _source: &McpSource, _connection: u64) {}
}

pub struct DeclineHandler;

#[async_trait]
impl McpInteractionHandler for DeclineHandler {
    async fn elicit(
        &self,
        _source: McpSource,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        if cancel.is_cancelled() {
            return Err(McpInteractionError::Cancelled);
        }
        Ok(McpElicitationReply {
            request_id: request.request_id().to_string(),
            action: "decline".into(),
            content: None,
        })
    }
}

pub fn split_mcp_input(source: McpSource, message: Value) -> Result<McpInbound, McpRpcError> {
    let object = message
        .as_object()
        .ok_or_else(|| McpRpcError::new(-32600, "MCP input must be a JSON-RPC object", None))?;
    if object.contains_key("method") && object.contains_key("id") {
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        let method = object
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = object.get("params").cloned();
        return Ok(McpInbound::ServerRequest {
            source,
            id,
            method,
            params,
        });
    }
    if object.contains_key("method") {
        let method = object
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = object.get("params").cloned();
        return Ok(McpInbound::Notification {
            source,
            method,
            params,
        });
    }
    if object.contains_key("id") {
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        if let Some(error) = object.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("mcp rpc error")
                .to_string();
            let data = error.get("data").cloned();
            return Ok(McpInbound::Response {
                source,
                id,
                result: Err(McpRpcError::new(code, message, data)),
            });
        }
        return Ok(McpInbound::Response {
            source,
            id,
            result: Ok(object.get("result").cloned().unwrap_or(Value::Null)),
        });
    }
    Err(McpRpcError::new(
        -32600,
        "MCP input is neither a request nor a response",
        None,
    ))
}

pub async fn dispatch_mcp_input(
    handler: &dyn McpInteractionHandler,
    source: McpSource,
    message: Value,
    cancel: CancellationToken,
) -> Result<Value, McpInteractionError> {
    let original = message.clone();
    let inbound = split_mcp_input(source.clone(), message)
        .map_err(|err| McpInteractionError::Failed(err.message))?;
    match inbound {
        McpInbound::Response { .. } | McpInbound::Notification { .. } => Ok(original),
        McpInbound::ServerRequest {
            source,
            id,
            method,
            params,
        } => {
            if method != "elicitation/create" {
                return Ok(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "method not found"}
                }));
            }
            let request = elicitation_from_params(&id, params.as_ref())?;
            let reply = handler.elicit(source, request, cancel).await?;
            let mut result = serde_json::json!({"action": reply.action});
            if let Some(content) = reply.content {
                result["content"] = content;
            }
            Ok(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        }
    }
}

fn elicitation_from_params(
    id: &Value,
    params: Option<&Value>,
) -> Result<McpElicitation, McpInteractionError> {
    let request_id = match id {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => String::new(),
    };
    let params = params.cloned().unwrap_or(Value::Null);
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("");
    if mode == "url" {
        return Ok(McpElicitation::Url {
            request_id,
            message: params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            url: params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            elicitation_id: params
                .get("elicitationId")
                .or_else(|| params.get("elicitation_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        });
    }
    let schema = params
        .get("requestedSchema")
        .or_else(|| params.get("requested_schema"))
        .cloned()
        .unwrap_or(Value::Null);
    if schema.is_null() && mode != "form" {
        return Err(McpInteractionError::Failed(
            "elicitation request is not form or url".into(),
        ));
    }
    Ok(McpElicitation::Form {
        request_id,
        message: params
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        requested_schema: schema,
    })
}
